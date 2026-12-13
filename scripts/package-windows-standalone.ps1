# Package the native console executable; never publishes or uploads.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('darkmode','lightweight')][string]$Edition,
    [Parameter(Mandatory)][ValidatePattern('^[0-9]+\.[0-9]+\.[0-9]+$')][string]$Version,
    [Parameter(Mandatory)][string]$Binary,
    [Parameter(Mandatory)][string]$CargoLog,
    [Parameter(Mandatory)][AllowEmptyString()][string]$Python,
    [Parameter(Mandatory)][string]$Bash,
    [Parameter(Mandatory)][string]$OutputDirectory
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $IsWindows -or [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -cne 'X64' -or
    -not [Environment]::Is64BitProcess -or $env:GITHUB_ACTIONS -cne 'true' -or
    $env:RUNNER_ENVIRONMENT -cne 'github-hosted' -or $env:RUNNER_OS -cne 'Windows' -or $env:RUNNER_ARCH -ne 'X64') {
    throw 'The portable acceptance gate requires a GitHub-hosted Windows x64 job.'
}
if ($env:RUSTUP_TOOLCHAIN -cne '1.98.1') { throw 'Expected the pinned Rust 1.98.1 toolchain.' }
if ([string]::IsNullOrWhiteSpace($Python) -or -not [IO.Path]::IsPathFullyQualified($Python) -or
    [IO.Path]::GetFileName($Python) -ine 'python.exe' -or -not [IO.File]::Exists($Python)) {
    throw 'Windows portable fixture failed: select-pinned-test-python'
}
if (-not [IO.Path]::IsPathFullyQualified($Bash) -or [IO.Path]::GetFileName($Bash) -ine 'bash.exe' -or
    -not [IO.File]::Exists($Bash)) {
    throw 'Windows portable fixture failed: locate-git-bash'
}
if (Test-Path -LiteralPath $OutputDirectory) { throw 'Expected a new portable artifact directory.' }
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$sourceExe = (Resolve-Path -LiteralPath $Binary).Path
$buildLog = (Resolve-Path -LiteralPath $CargoLog).Path
$versionCheck = 'import sys, struct, tomllib; assert sys.implementation.name == "cpython" and sys.version_info[:3] == (3, 13, 17) and struct.calcsize("P") == 8; print(tomllib.load(open(sys.argv[1], "rb"))["workspace"]["package"]["version"])'
try {
    $appVersion = & $Python -I -B -c $versionCheck (Join-Path $root 'rust/Cargo.toml') 2>$null
    if ($LASTEXITCODE -ne 0 -or $appVersion -isnot [string]) { throw 'Could not read runtime version.' }
} catch { throw 'Windows portable fixture failed: bootstrap-pinned-test-python' }
if ($appVersion -cne $Version) { throw 'Actual Cargo version differs from the requested release.' }

$sourceRevision = & git -C $root rev-parse --verify HEAD
if ($LASTEXITCODE -ne 0 -or $sourceRevision -cnotmatch '^[0-9a-f]{40}$' -or $sourceRevision -cne $env:GITHUB_SHA) {
    throw 'The portable artifact must match the selected source commit.'
}
& git -C $root diff --quiet HEAD -- 2>$null
if ($LASTEXITCODE -ne 0) { throw 'The portable artifact must come from an unchanged checkout.' }
$rustVersion = & rustup run $env:RUSTUP_TOOLCHAIN rustc --version
if ($LASTEXITCODE -ne 0 -or $rustVersion -notmatch '^rustc 1\.98\.1 ') { throw 'Unexpected Rust compiler.' }
$sysroot = & rustup run $env:RUSTUP_TOOLCHAIN rustc --print sysroot
if ($LASTEXITCODE -ne 0 -or -not $sysroot) { throw 'Could not locate standard-library notices.' }
$stdLicense = Join-Path $sysroot 'share/doc/rust/COPYRIGHT-library.html'

function Get-Sha256([string]$Path) {
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Expand-CheckedPortableArchive([string]$Archive, [string]$Payload, [string]$Destination, [string[]]$Names) {
    $read = [IO.Compression.ZipFile]::OpenRead($Archive)
    try {
        $seen = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
        foreach ($entry in $read.Entries) {
            if ($entry.FullName -cnotin $Names -or -not $seen.Add($entry.FullName) -or $entry.Length -le 0) {
                throw 'Unexpected portable archive entry.'
            }
        }
        if ($seen.Count -ne $Names.Count) { throw 'The portable archive is incomplete.' }
    } finally { $read.Dispose() }
    [IO.Compression.ZipFile]::ExtractToDirectory($Archive, $Destination)
    foreach ($name in $Names) {
        if ((Get-Sha256 (Join-Path $Payload $name)) -cne (Get-Sha256 (Join-Path $Destination $name))) {
            throw 'The portable archive changed a verified payload file.'
        }
    }
}

$edition = $Edition.ToLowerInvariant()
$archiveName = "$edition-rust-v$Version-windows-x64.zip"
$exe = "$edition.exe"
$names = @($exe, 'LICENSE', 'THIRD_PARTY_NOTICES.md', 'RUST-THIRD-PARTY-NOTICES.txt',
           'RUST-STANDARD-LIBRARY-COPYRIGHT.html', 'BUILD.txt', 'README.txt')
$work = Join-Path ([IO.Path]::GetTempPath()) ([Guid]::NewGuid().ToString('N'))
$payload = Join-Path $work 'files'
$unpacked = Join-Path $work 'unpacked'
$zip = Join-Path $work $archiveName
New-Item -ItemType Directory -Path $work, $payload | Out-Null
try {
    Copy-Item -LiteralPath $sourceExe -Destination (Join-Path $payload $exe)
    Copy-Item -LiteralPath (Join-Path $root 'LICENSE') -Destination $payload
    Copy-Item -LiteralPath (Join-Path $root 'licenses/third-party.md') -Destination (Join-Path $payload 'THIRD_PARTY_NOTICES.md')
    Copy-Item -LiteralPath $stdLicense -Destination (Join-Path $payload 'RUST-STANDARD-LIBRARY-COPYRIGHT.html')
    try {
        & $Python -I -B (Join-Path $PSScriptRoot 'collect-rust-notices.py') --without-nsis --cargo-log $buildLog --binary $sourceExe --workspace (Join-Path $root 'rust') --out (Join-Path $payload 'RUST-THIRD-PARTY-NOTICES.txt') 2>$null
        if ($LASTEXITCODE -ne 0) { throw 'Notice collector returned a failure.' }
    } catch { throw 'Could not collect full Rust dependency notices.' }
    @("Application: $edition $Version", "Source commit: $sourceRevision", 'Target: x86_64-pc-windows-msvc',
      "Rust: $rustVersion", 'Platform: unsigned Windows x64 portable console executable; Git Bash for shell tools') |
        Set-Content -LiteralPath (Join-Path $payload 'BUILD.txt') -Encoding ascii
    @("$edition $Version, native Rust console app for Windows x64.", '',
      'Extract the whole ZIP. In a terminal here, check the version, then start the app:',
      "  .\$exe --version", "  .\$exe", '',
      'This unsigned portable executable has no installer and does not change PATH.',
      'Install Git for Windows (Git Bash) to run shell tools; use trusted workspaces.',
      'A live provider is optional until you start a model call; configure it with /connect.') |
        Set-Content -LiteralPath (Join-Path $payload 'README.txt') -Encoding ascii
    $members = foreach ($name in $names) { Join-Path $payload $name }
    Compress-Archive -LiteralPath $members -DestinationPath $zip
    Expand-CheckedPortableArchive $zip $payload $unpacked $names

    # Execute only through the exact ordinary-user standalone gate: PE, version,
    # real Git Bash invocation, loopback model exchange and resume. Do not fetch
    # or build an installer, and never run the app from this elevated process.
    & (Join-Path $PSScriptRoot 'run_windows_standard_user.ps1') -Edition $edition -Binary (Join-Path $unpacked $exe) -Bash $Bash -Python $Python -StandaloneOnly

    New-Item -ItemType Directory -Path $OutputDirectory | Out-Null
    $outZip = Join-Path $OutputDirectory $archiveName
    Copy-Item -LiteralPath $zip -Destination $outZip
    if ((Get-Sha256 $outZip) -cne (Get-Sha256 $zip)) { throw 'The portable output archive changed after verification.' }
    "$(Get-Sha256 $outZip)  $archiveName" |
        Set-Content -LiteralPath (Join-Path $OutputDirectory 'SHA256SUMS') -Encoding ascii
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force
}
