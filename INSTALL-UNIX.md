# Install or update on macOS and Linux

Use the [latest stable release](https://github.com/spflw/lightweight-rust/releases/latest) of lightweight-rust. The installer checks the official repository's latest published stable release by default and selects the standalone executable for your platform. It copies the matching project license and platform notices from an immutable revision of this repository. No ZIP or TAR file is required. The installer uses curl and an existing Python 3.9+; the installed CLI does not need system Python.

- **macOS:** Apple Silicon (arm64), native terminal; declared minimum macOS 11.0. Builds are ad-hoc signed, not Apple-notarized. macOS may block them. The installer does not change Gatekeeper or quarantine settings.
- **Linux:** x86-64, glibc 2.39 or newer. This is not an Alpine/musl, Linux ARM, or Intel Mac build.

Download the reviewed install.sh from this repository and compare its SHA-256 with the README before running:

    sh ./install.sh

Run the same installer to update. It verifies the raw executable against GitHub's published release asset size and SHA-256, then verifies LICENSE and the platform notes against the repository's versioned notices record before installation. These checks use the same publisher's HTTPS metadata, not an independent signature. It skips re-downloading a healthy current version. It does not update the script, make background checks, edit shell startup files, use sudo, launch the app, or change another installed tool.

    sh ./install.sh --version v1.0.0
    sh ./install.sh --print-target
    "$HOME/.local/bin/lightweight-rust" --version
    "$HOME/.local/bin/lightweight-rust"

An explicit stable version is optional. Neither selection method silently downgrades an installation. For a different provider, enter /connect, then choose its model with /models.

## Repair, rollback, and uninstall

    sh ./install.sh --repair
    sh ./install.sh --rollback
    sh ./install.sh --uninstall

Repair stages fresh verified files without deleting the damaged copy or replacing an unrelated command. Rollback uses the previous healthy managed version, if present, with no network request. Uninstall removes only the owned launcher and unmodified managed bundles. It preserves app settings, credentials and sessions (default: ~/.lightweight, or your configured home), other tools, and altered or unrecognized files.

If the installer process is interrupted or killed, rerun the same verified installer. A new launcher is not visible until the complete payload and its ownership record are ready. Recovery was tested for process termination only, not for an operating-system crash or loss of power; recovery from those events is not guaranteed. Hidden preparation directories can remain and may contain payload files. The installer ignores them; do not delete any path you cannot identify.

## Manual download

In the Release, pick the standalone executable ending in -macos-arm64 or -linux-x86_64. Compare its SHA-256 and size with the exact asset fields from the [GitHub Releases API](https://docs.github.com/en/rest/releases/assets). The release's linked [versioned dependency notices](release-notices/) and [LICENSE](LICENSE) live in this repository rather than in Release assets. On Unix, a browser download may need chmod u+x on the verified executable. Run it from the download directory to check --version. The executable does not need to be unpacked.
