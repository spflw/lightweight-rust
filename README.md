# Netcrawler Lightweight · Rust

Lightweight gives smaller models a focused prompt and structured read, edit, write, find, grep and image tools alongside Bash.

This workspace builds one console executable, `lightweight`. It is a standalone source export from the
[FreeHand](https://github.com/microsoft/FreeHand) fork, not a desktop app or a published release.

## Build and run

From this checkout, using stable Rust and [Cargo](https://doc.rust-lang.org/cargo/):

```sh
cargo build --manifest-path rust/Cargo.toml --release --locked
./rust/target/release/lightweight --version
./rust/target/release/lightweight
```

Open `/connect` to configure a provider or `/models` (Alt+P) to choose one of its models. Alt+D saves that
pair for new chats. Changing providers in a current chat requires an explicit history-sharing decision; a
cross-protocol switch shares only the visible conversation text on the next prompt. Shell commands run with
your permissions. Use trusted workspaces.

## Windows x64

The manual [Windows build workflow](.github/workflows/build-windows-x64.yml) targets native PE32+ x64.
Its offline gate checks the intended console executable, mock model exchange, a Git Bash command, and resuming
the same temporary session. It does not publish releases or certify the terminal UI or live provider sign-in.
See [WINDOWS.md](WINDOWS.md) for the current validation status and known platform limits.

## Attribution

Derived from Microsoft’s [FreeHand](https://github.com/microsoft/FreeHand). See [LICENSE](LICENSE) and
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
