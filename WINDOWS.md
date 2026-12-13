# Windows x64

## Download and run

Download [lightweight-rust-v1.0.0-windows-x64.exe](https://github.com/spflw/lightweight-rust/releases/download/v1.0.0/lightweight-rust-v1.0.0-windows-x64.exe) from the [official v1.0.0 release](https://github.com/spflw/lightweight-rust/releases/tag/v1.0.0).
This is an unsigned native x64 console app, not Setup. You do not need Rust or Python to run it.

- Install the [Microsoft Visual C++ v14 Redistributable (x64)](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist/) if it is not already present.
- Shell tools use Bash from [Git for Windows](https://gitforwindows.org/), not the System32/WSL Bash shim.
  If Git is installed outside the standard directories, set `FREEHAND_BASH` to its absolute
  `bin\bash.exe` path.

If Windows or your organization's policy blocks the unsigned file, do not bypass the block
or disable SmartScreen.

Open PowerShell in the download folder:

```powershell
.\lightweight-rust-v1.0.0-windows-x64.exe --version
.\lightweight-rust-v1.0.0-windows-x64.exe
```

## What was tested

The [native Windows Server 2022 x64 run](https://github.com/spflw/lightweight-rust/actions/runs/49046419033) tested the MSVC build as a
standard user: version output, a loopback test provider, a Git Bash command, and resuming
the same session. The published executable matches the tested build. This smoke does not
verify the full-screen console UI, job cancellation, private-home ACL edge cases, or live sign-in.

The separate PowerShell installer is not published.

## Build and smoke-test from source

On native Windows x64, install stable Rust, the MSVC C++ build tools and Windows SDK,
x64 CPython 3.13 (for the smoke test), and Git for Windows:

```powershell
rustup target add x86_64-pc-windows-msvc
cargo build --manifest-path rust/Cargo.toml --release --locked --target x86_64-pc-windows-msvc
$exe = Join-Path $PWD 'rust/target/x86_64-pc-windows-msvc/release/lightweight.exe'
$bash = Join-Path $env:ProgramFiles 'Git/bin/bash.exe'
python -I -B scripts/smoke-cli.py --edition lightweight --expect-pe --exe $exe --bash $bash
```

The smoke uses a temporary application home, an explicit Bash path, and a loopback-only fake provider.
No account, API key, browser sign-in, or external provider is needed. The
[portable build workflow](.github/workflows/build-windows-standalone-x64.yml) retains its checked
artifact and checksum; it does not publish a release.

Git-based `/diff` and `/undo` snapshots and ACP stdio are disabled on Windows.
Hooks must be Windows-compatible programs.
