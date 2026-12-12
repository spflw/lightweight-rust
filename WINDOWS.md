# Windows x64 status

This is an unpublished source export. A cross-compiled PE file is not proof of running on a native Windows
machine. The manual Actions job targeted at Windows Server 2022 x64 has not been run as part of this export.

The companion `lightweight-rust-windows-x64.exe` was cross-built on macOS with Rust 1.98.1, MinGW and the
`x86_64-pc-windows-gnu` target. Its PE32+ AMD64 console header, SHA-256 and imported Windows system libraries
were checked. It is unsigned and has not been executed on native Windows. The workflow below instead builds
with Microsoft's native linker and checks the actual app on its Windows runner.

On native Windows x64, with stable Rust, x64 CPython 3.13 and Git for Windows installed:

```powershell
rustup target add x86_64-pc-windows-msvc
cargo build --manifest-path rust/Cargo.toml --release --locked --target x86_64-pc-windows-msvc
$exe = Join-Path $PWD 'rust/target/x86_64-pc-windows-msvc/release/lightweight.exe'
$bash = Join-Path $env:ProgramFiles 'Git/bin/bash.exe'
python -I -B scripts/smoke-cli.py --edition lightweight --expect-pe --exe $exe --bash $bash
```

The smoke uses a temporary application home, an explicit Bash path, and a loopback-only fake provider.
No account, API key, browser sign-in, or external provider is needed. The workflow retains an unsigned
artifact and its SHA-256 only after the gate succeeds; it has no release or upload-to-registry step.

Use Git for Windows Bash, not the Windows System32/WSL Bash shim. If it is installed outside the standard
Git directories, set `FREEHAND_BASH` to the absolute path ending in `bin\bash.exe`. Git-based `/diff`
and `/undo` snapshots and ACP stdio are disabled on Windows. Hooks must be Windows-compatible programs.
The full-screen console UI, job cancellation, private-home ACL behavior, and live sign-in still need
validation on a real Windows machine.
