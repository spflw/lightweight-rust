# Netcrawler Lightweight · Rust

Lightweight gives smaller models a focused prompt and structured read, edit, write, find, grep and image tools alongside Bash.

This workspace builds one console executable, `lightweight`. It is a standalone source export from the
[FreeHand](https://github.com/microsoft/FreeHand) fork, not a desktop app.

## Install or update from a release

Use the [latest stable release](https://github.com/spflw/lightweight-rust/releases/latest) on
Apple Silicon (macOS 11+) or x86_64 Linux (glibc 2.39+). To install, you need
curl and Python 3.9+; the installed CLI does not need system Python.

Review the [pinned installer source](https://github.com/spflw/lightweight-rust/blob/9673a4637f93dfdce1b7b5a295a9600a1c691bae/install.sh).
This command saves it to a new directory, checks its SHA-256, then installs **only if the check passes**:

```sh
(
  installer_dir="$(mktemp -d "${TMPDIR:-/tmp}/lightweight-rust-installer.XXXXXX")" || exit 1
  installer="$installer_dir/install.sh"
  curl -q --proto '=https' --tlsv1.2 -fsS -o "$installer" \
    'https://raw.githubusercontent.com/spflw/lightweight-rust/9673a4637f93dfdce1b7b5a295a9600a1c691bae/install.sh' || exit 1

  if command -v shasum >/dev/null 2>&1; then
    digest="$(shasum -a 256 < "$installer")" || exit 1
  elif command -v sha256sum >/dev/null 2>&1; then
    digest="$(sha256sum < "$installer")" || exit 1
  else
    printf '%s\n' 'Install requires shasum or sha256sum; nothing was run.' >&2
    exit 1
  fi
  if [ "${digest%% *}" != 'f377406c97d88d946c15b8c1fb719bbd08fcf1d8f9b9e1ab59c4d7594058ff85' ]; then
    printf '%s\n' 'Installer SHA-256 mismatch; the installer was not run.' >&2
    exit 1
  fi

  sh "$installer"
)
```

Rerun the same installer to update lightweight-rust. It installs the latest stable standalone
executable and its verified license/notices without changing other tools, shell settings,
or your app data. On success it prints commands to check the version, start and uninstall;
it does not launch the app. In the app, use /connect for a non-default provider, then /models
to choose its model.

Prefer your browser? Download the platform executable from the Release and keep the matching version's [repository notices](release-notices/). Compare the executable's size and SHA-256 with its exact asset fields in the [GitHub Releases API](https://docs.github.com/en/rest/releases/assets). No ZIP or TAR file is needed. macOS builds are not notarized. See
[manual install, repair, rollback, and uninstall](INSTALL-UNIX.md) or the
[native Windows notes](WINDOWS.md).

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

## macOS (Apple Silicon) and Linux (x86_64)

The manual [macOS and Linux workflow](.github/workflows/build-unix-native.yml) builds this edition
with locked Rust dependencies, archives the actual license and copyright notices, and exercises the
extracted CLI with a loopback model, Bash command, and session resume before retaining an artifact.
The workflow does not create GitHub Releases. macOS binaries are ad-hoc signed, not notarized. The
Linux build is for glibc-based distros, not for Alpine Linux. The artifact includes observed platform
requirements, its source commit, and a SHA-256 checksum.

## Windows x64

The manual [Windows build workflow](.github/workflows/build-windows-x64.yml) targets native PE32+ x64.
Its offline gate checks the intended console executable, mock model exchange, a Git Bash command, and resuming
the same temporary session. It does not publish releases or certify the terminal UI or live provider sign-in.
See [WINDOWS.md](WINDOWS.md) for the current validation status and known platform limits.

## Attribution

Derived from Microsoft’s [FreeHand](https://github.com/microsoft/FreeHand). See [LICENSE](LICENSE) and
[third-party notices](licenses/third-party.md).
