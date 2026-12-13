[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('darkmode','lightweight')][string]$Edition,
    [Parameter(Mandatory)][string]$Binary,
    [Parameter(Mandatory)][string]$CargoLog,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [Parameter(Mandatory)][AllowEmptyString()][string]$Bash,
    [Parameter(Mandatory)][AllowEmptyString()][string]$Python
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $IsWindows -or [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -ne 'X64' -or [IntPtr]::Size -ne 8) {
    throw 'This native setup acceptance requires an x64 Windows runner with x64 PowerShell.'
}

$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$sourceExe = (Resolve-Path -LiteralPath $Binary).Path
$buildLog = (Resolve-Path -LiteralPath $CargoLog).Path
$out = (Resolve-Path -LiteralPath $OutputDirectory).Path
$manifest = Join-Path $root 'rust/Cargo.toml'
$edition = $Edition.ToLowerInvariant()
$title = if ($edition -eq 'darkmode') { 'Darkmode' } else { 'Lightweight' }
$appName = "$edition.exe"
$setupName = "$edition-rust-windows-x64-setup.exe"
$dest = Join-Path $out $setupName
$checksumFile = Join-Path $out 'SHA256SUMS.txt'
if (Test-Path -LiteralPath $dest) { throw 'Refusing to overwrite an existing setup artifact.' }
if (-not (Test-Path -LiteralPath $checksumFile -PathType Leaf)) {
    throw 'Expected portable executable checksums before setup packaging.'
}

function Select-FixtureExecutable([string]$FilePath, [string]$ExpectedName, [string]$Stage) {
    try {
        if ([string]::IsNullOrWhiteSpace($FilePath) -or -not [IO.Path]::IsPathFullyQualified($FilePath)) {
            throw 'Expected an absolute native tool path.'
        }
        $exactPath = [IO.Path]::GetFullPath($FilePath)
        if ([IO.Path]::GetFileName($exactPath) -ine $ExpectedName -or -not [IO.File]::Exists($exactPath)) {
            throw 'The expected native tool was not found.'
        }
        return $exactPath
    } catch { throw ('Windows installer fixture failed: ' + $Stage) }
}

# The pinned setup-python action reports the absolute executable. Do not select
# from PATH: Get-Command with -CommandType can return an array of candidates.
$testPython = Select-FixtureExecutable $Python 'python.exe' 'select-pinned-test-python'
$gitBash = Select-FixtureExecutable $Bash 'bash.exe' 'locate-git-bash'
try {
    $readVersion = 'import sys, struct, tomllib; assert sys.implementation.name == "cpython" and sys.version_info[:3] == (3, 13, 17) and struct.calcsize("P") == 8; print(tomllib.load(open(sys.argv[1], "rb"))["workspace"]["package"]["version"])'
    $buildVersion = & $testPython -I -B -c $readVersion $manifest 2>$null
    if ($LASTEXITCODE -ne 0 -or $buildVersion -isnot [string] -or $buildVersion -notmatch '^\d+\.\d+\.\d+$') {
        throw 'Could not bootstrap the pinned interpreter and read the Rust app version.'
    }
} catch { throw 'Windows installer fixture failed: bootstrap-pinned-test-python' }

function Get-Sha256([string]$Path) {
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Assert-Bootstrap([string]$Path) {
    $stream = [System.IO.BinaryReader]::new([System.IO.File]::OpenRead($Path))
    try {
        if ($stream.ReadUInt16() -ne 0x5a4d) { throw 'Setup has no MZ header.' }
        $stream.BaseStream.Position = 0x3c
        $pe = $stream.ReadUInt32()
        $stream.BaseStream.Position = $pe
        if ($stream.ReadUInt32() -ne 0x4550 -or $stream.ReadUInt16() -ne 0x14c) {
            throw 'Unexpected NSIS bootstrap architecture.'
        }
    } finally { $stream.Dispose() }
    $bytes = [System.IO.File]::ReadAllBytes($Path)
    $text = [System.Text.Encoding]::ASCII.GetString($bytes)
    if (-not $text.Contains('requestedExecutionLevel level="asInvoker"')) {
        throw 'Setup does not request the current user execution level.'
    }
}

# The scratch directory is created anew under this runner's temporary directory.
$work = Join-Path ([System.IO.Path]::GetTempPath()) ([Guid]::NewGuid().ToString('N'))
$payload = Join-Path $work 'payload'
$tool = Join-Path $work 'nsis'
$zip = Join-Path $work 'nsis-3.13.zip'
$setup = Join-Path $work $setupName
$oldNsisDir = [Environment]::GetEnvironmentVariable('NSISDIR', 'Process')
New-Item -ItemType Directory -Path $work, $payload | Out-Null
try {
    # Use the exact official Unicode Windows build, without installing NSIS
    # globally or relying on whichever version the runner image bundles.
    # Try independently hosted byte-identical copies; never change the publisher pin.
    # A CDN can return an HTTP 200 landing page rather than a ZIP on a Windows runner.
    $nsisHash = 'ba63dffc4410ee89193e1cb5a41989991bd77c61068da17e3156d136b7b0b3d8'
    $nsisSize = 2363925
    $nsisUrls = @(
        'https://github.com/tauri-apps/binary-releases/releases/download/nsis-3.13/nsis-3.13.zip',
        'https://pilotfiber.dl.sourceforge.net/project/nsis/NSIS%203/3.13/nsis-3.13.zip',
        'https://netix.dl.sourceforge.net/project/nsis/NSIS%203/3.13/nsis-3.13.zip'
    )
    $curl = Join-Path $env:SystemRoot 'System32/curl.exe'
    $verifiedZip = $false
    foreach ($url in $nsisUrls) {
        Remove-Item -LiteralPath $zip -Force -ErrorAction SilentlyContinue
        try {
            & $curl --disable --fail --silent --show-error --proto '=https' --proto-redir '=https' --location --max-redirs 6 --connect-timeout 8 --max-time 30 --max-filesize $nsisSize --output $zip $url 2>$null | Out-Null
            if ($LASTEXITCODE -eq 0 -and (Test-Path -LiteralPath $zip -PathType Leaf) -and
                (Get-Item -LiteralPath $zip).Length -eq $nsisSize -and (Get-Sha256 $zip) -ceq $nsisHash) {
                $verifiedZip = $true
                break
            }
        } catch { } # Try the next source without printing unexpected response data.
    }
    if (-not $verifiedZip) { throw 'No NSIS 3.13 mirror returned the publisher-verified ZIP.' }
    Expand-Archive -LiteralPath $zip -DestinationPath $tool
    $nsis = @(Get-ChildItem -LiteralPath $tool -Filter 'makensis.exe' -File -Recurse |
        Where-Object { Test-Path -LiteralPath (Join-Path $_.DirectoryName 'Include/MUI2.nsh') -PathType Leaf })
    if ($nsis.Count -ne 1) { throw 'Could not find the official NSIS compiler and stubs in the archive.' }
    $env:NSISDIR = $nsis[0].DirectoryName
    $compiler = $nsis[0].FullName
    $compilerVersion = & $compiler '/VERSION' | Out-String
    if ($LASTEXITCODE -ne 0 -or $compilerVersion.Trim() -ne 'v3.13') {
        throw 'Unexpected MakeNSIS version.'
    }

    # Stage only the exact binary and its license/attribution files.
    $payloadExe = Join-Path $payload $appName
    Copy-Item -LiteralPath $sourceExe -Destination $payloadExe
    Copy-Item -LiteralPath (Join-Path $root 'LICENSE') -Destination $payload
    Copy-Item -LiteralPath (Join-Path $root 'licenses/third-party.md') -Destination (Join-Path $payload 'THIRD_PARTY_NOTICES.md')
    Copy-Item -LiteralPath (Join-Path $env:NSISDIR 'COPYING') -Destination (Join-Path $payload 'NSIS-COPYING.txt')
    # Use the exact compiler-artifact records and the full license texts in
    # their upstream source packages, including nested vendored notices.
    $noticePath = Join-Path $payload 'RUST-THIRD-PARTY-NOTICES.txt'
    try {
        & $testPython -I -B (Join-Path $PSScriptRoot 'collect-rust-notices.py') --cargo-log $buildLog --binary $sourceExe --workspace (Join-Path $root 'rust') --out $noticePath 2>$null
        if ($LASTEXITCODE -ne 0) { throw 'Notice collector returned a failure.' }
    } catch { throw 'Could not collect full Rust dependency notices.' }
    $sysroot = & rustc --print sysroot
    if ($LASTEXITCODE -ne 0 -or -not $sysroot) { throw 'Could not locate the Rust build toolchain.' }
    $stdCopyright = Join-Path $sysroot 'share/doc/rust/COPYRIGHT-library.html'
    if (-not (Test-Path -LiteralPath $stdCopyright -PathType Leaf)) {
        & rustup component add rust-docs
        if ($LASTEXITCODE -ne 0) { throw 'The exact toolchain standard-library notices could not be installed.' }
    }
    $runtimePath = Join-Path $payload 'RUST-STANDARD-LIBRARY-COPYRIGHT.html'
    Copy-Item -LiteralPath $stdCopyright -Destination $runtimePath
    $size = [int][Math]::Ceiling(((Get-ChildItem -LiteralPath $payload -File | Measure-Object -Property Length -Sum).Sum) / 1024)
    $template = Join-Path $PSScriptRoot 'windows-installer.nsi'
    # Give native MakeNSIS complete host paths without mixing path separators.
    $inputs = [ordered]@{
        PAYLOAD_APP = $payloadExe
        PAYLOAD_LICENSE = (Join-Path $payload 'LICENSE')
        PAYLOAD_PROJECT_NOTICE = (Join-Path $payload 'THIRD_PARTY_NOTICES.md')
        PAYLOAD_RUST_NOTICE = $noticePath
        PAYLOAD_RUST_STD = $runtimePath
        PAYLOAD_NSIS_NOTICE = (Join-Path $payload 'NSIS-COPYING.txt')
    }
    $makeArgs = @('/WX', '/V2', "/DAPP_EDITION=$edition", "/DAPP_TITLE=$title", "/DAPP_EXE=$appName",
                  "/DAPP_VERSION=$buildVersion", "/DAPP_KIB=$size", "/DSETUP_EXE=$setup")
    foreach ($key in $inputs.Keys) {
        $file = Get-Item -LiteralPath $inputs[$key] -ErrorAction SilentlyContinue
        if ($null -eq $file -or $file.PSIsContainer -or $file.Length -le 0) {
            throw "Required setup payload was not staged: $key"
        }
        $makeArgs += "/D$key=$($file.FullName)"
    }
    if ((Get-Sha256 $payloadExe) -cne (Get-Sha256 $sourceExe)) { throw 'Staged setup payload differs from the native CLI.' }
    & $compiler @makeArgs $template
    if ($LASTEXITCODE -ne 0) { throw 'MakeNSIS failed.' }
    Assert-Bootstrap $setup

    # Both the standalone binary and the installed copy run under a genuine,
    # separate standard Users account. The elevated build never runs the CLI.
    & (Join-Path $PSScriptRoot 'run_windows_standard_user.ps1') -Edition $edition -Binary $sourceExe -Setup $setup -Bash $gitBash -Python $testPython -Payload $payload

    # Move setup into the Actions artifact only after native verification.
    Copy-Item -LiteralPath $setup -Destination $dest
    Copy-Item -LiteralPath $noticePath, $runtimePath, (Join-Path $payload 'NSIS-COPYING.txt') -Destination $out
    "$(Get-Sha256 $dest)  $setupName" | Add-Content -LiteralPath $checksumFile -Encoding ascii
    Write-Host "$($title): standalone and installed CLI, quiet setup and uninstall passed under the standard account."
} finally {
    [Environment]::SetEnvironmentVariable('NSISDIR', $oldNsisDir, 'Process')
    Remove-Item -LiteralPath $work -Recurse -Force
}
