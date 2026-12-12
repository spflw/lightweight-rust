[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('darkmode','lightweight')][string]$Edition,
    [Parameter(Mandatory)][string]$Binary,
    [Parameter(Mandatory)][string]$CargoLog,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [Parameter(Mandatory)][string]$Bash
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not $IsWindows -or [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() -ne 'X64' -or [IntPtr]::Size -ne 8) {
    throw 'This native setup acceptance requires an x64 Windows runner with x64 PowerShell.'
}

$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$sourceExe = (Resolve-Path -LiteralPath $Binary).Path
$buildLog = (Resolve-Path -LiteralPath $CargoLog).Path
$gitBash = (Resolve-Path -LiteralPath $Bash).Path
$out = (Resolve-Path -LiteralPath $OutputDirectory).Path
$manifest = Join-Path $root 'rust/Cargo.toml'
$edition = $Edition.ToLowerInvariant()
$title = if ($edition -eq 'darkmode') { 'Darkmode' } else { 'Lightweight' }
$appName = "$edition.exe"
$setupName = "$edition-rust-windows-x64-setup.exe"
$dest = Join-Path $out $setupName
$checksumFile = Join-Path $out 'SHA256SUMS.txt'
$local = [Environment]::GetFolderPath([Environment+SpecialFolder]::LocalApplicationData)
$programs = [Environment]::GetFolderPath([Environment+SpecialFolder]::Programs)
if (-not $local -or -not $programs) { throw 'The Windows user profile folders are unavailable.' }
$installDir = Join-Path $local "Programs\FreeHand\$title Rust"
$installExe = Join-Path $installDir $appName
$uninstallExe = Join-Path $installDir 'Uninstall.exe'
$shortcut = Join-Path $programs "FreeHand $title (Rust).lnk"
$registry = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\FreeHand.$title.Rust"
foreach ($path in @($installDir, $shortcut, $registry, $dest)) {
    if (Test-Path -LiteralPath $path) { throw "Native acceptance requires a fresh runner. Already exists: $path" }
}
if (-not (Test-Path -LiteralPath $checksumFile -PathType Leaf)) {
    throw 'Expected portable executable checksums before setup packaging.'
}

$buildVersion = & python -I -B -c "import sys,tomllib; print(tomllib.load(open(sys.argv[1], 'rb'))['workspace']['package']['version'])" $manifest
if ($LASTEXITCODE -ne 0 -or $buildVersion -notmatch '^\d+\.\d+\.\d+$') { throw 'Could not read the Rust app version.' }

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
$unknownFile = Join-Path $installDir ("keep-" + [Guid]::NewGuid().ToString('N') + ".txt")
$configHome = Join-Path $work 'private-app-home'
$config = Join-Path $configHome 'config.json'
$homeVar = $edition.ToUpperInvariant() + '_HOME'
$oldHome = [Environment]::GetEnvironmentVariable($homeVar, 'Process')
$oldNsisDir = [Environment]::GetEnvironmentVariable('NSISDIR', 'Process')
$beganInstall = $false
New-Item -ItemType Directory -Path $work, $payload, $configHome | Out-Null
try {
    # Use the exact official Unicode Windows build, without installing NSIS
    # globally or relying on whichever version the runner image bundles.
    $nsisUrl = 'https://downloads.sourceforge.net/project/nsis/NSIS%203/3.13/nsis-3.13.zip'
    $nsisHash = 'ba63dffc4410ee89193e1cb5a41989991bd77c61068da17e3156d136b7b0b3d8'
    Invoke-WebRequest -Uri $nsisUrl -OutFile $zip -TimeoutSec 90 -MaximumRedirection 6
    if ((Get-Sha256 $zip) -ne $nsisHash) { throw 'Official NSIS zip SHA-256 did not match.' }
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
    & python -I -B (Join-Path $PSScriptRoot 'collect-rust-notices.py') --cargo-log $buildLog --binary $sourceExe --workspace (Join-Path $root 'rust') --out $noticePath
    if ($LASTEXITCODE -ne 0) { throw 'Could not collect full Rust dependency notices.' }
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
    & $compiler '/WX' '/V2' "/DAPP_EDITION=$edition" "/DAPP_TITLE=$title" "/DAPP_EXE=$appName" "/DAPP_VERSION=$buildVersion" "/DAPP_KIB=$size" "/DPAYLOAD_DIR=$payload" "/DSETUP_EXE=$setup" $template
    if ($LASTEXITCODE -ne 0) { throw 'MakeNSIS failed.' }
    Assert-Bootstrap $setup

    # No real model service, credentials, or profile configuration.
    [Environment]::SetEnvironmentVariable($homeVar, $configHome, 'Process')
    Set-Content -LiteralPath $config -Encoding ascii -Value '{"keep":"uninstaller fixture"}'
    $configDigest = Get-Sha256 $config
    $beganInstall = $true
    $process = Start-Process -FilePath $setup -ArgumentList '/S' -Wait -PassThru
    if ($process.ExitCode -ne 0) { throw "Quiet install exited $($process.ExitCode)." }
    foreach ($path in @($installExe, $uninstallExe, $shortcut, $registry)) {
        if (-not (Test-Path -LiteralPath $path)) { throw "Quiet install didn't create $path" }
    }
    if ((Get-ItemProperty -LiteralPath $registry).InstallLocation -ne $installDir) {
        throw 'Uninstall registry entry has the wrong per-user path.'
    }
    if ((Get-Sha256 $installExe) -ne (Get-Sha256 $sourceExe)) { throw 'Installed binary differs from the verified payload.' }
    foreach ($name in @('LICENSE','THIRD_PARTY_NOTICES.md','RUST-THIRD-PARTY-NOTICES.txt','RUST-STANDARD-LIBRARY-COPYRIGHT.html','NSIS-COPYING.txt')) {
        if ((Get-Sha256 (Join-Path $installDir $name)) -ne (Get-Sha256 (Join-Path $payload $name))) {
            throw "Installed notice differs from the verified input: $name"
        }
    }
    & python -I -B (Join-Path $PSScriptRoot 'smoke-cli.py') --edition $edition --expect-pe --exe $installExe --bash $gitBash
    if ($LASTEXITCODE -ne 0) { throw 'Installed CLI failed local Git Bash, model mock or resume smoke.' }

    # Also prove removal doesn't recurse into files it didn't install.
    Set-Content -LiteralPath $unknownFile -Encoding ascii -Value 'unrelated file preserved by uninstaller'
    $unknownDigest = Get-Sha256 $unknownFile
    $process = Start-Process -FilePath $uninstallExe -ArgumentList '/S' -Wait -PassThru
    if ($process.ExitCode -ne 0) { throw "Quiet uninstall exited $($process.ExitCode)." }
    foreach ($path in @($installExe, $uninstallExe, $shortcut, $registry)) {
        if (Test-Path -LiteralPath $path) { throw "Quiet uninstall left a setup-owned entry: $path" }
    }
    if ((Get-Sha256 $config) -ne $configDigest -or (Get-Sha256 $unknownFile) -ne $unknownDigest) {
        throw 'Uninstaller changed a user-data or unrelated file.'
    }
    Remove-Item -LiteralPath $unknownFile
    [System.IO.Directory]::Delete($installDir)

    # Move setup into the Actions artifact only after native verification.
    Copy-Item -LiteralPath $setup -Destination $dest
    Copy-Item -LiteralPath $noticePath, $runtimePath, (Join-Path $payload 'NSIS-COPYING.txt') -Destination $out
    "$(Get-Sha256 $dest)  $setupName" | Add-Content -LiteralPath $checksumFile -Encoding ascii
    Write-Host "$($title): native setup, packaged app loopback and resume, and uninstall passed."
} finally {
    # Attempt cleanup only for the fresh install we explicitly started.
    if ($beganInstall -and (Test-Path -LiteralPath $uninstallExe -PathType Leaf)) {
        try {
            Start-Process -FilePath $uninstallExe -ArgumentList '/S' -Wait | Out-Null
        } catch { Write-Warning 'Cleanup uninstall failed; this job uses a disposable runner.' }
    }
    if (Test-Path -LiteralPath $unknownFile -PathType Leaf) { Remove-Item -LiteralPath $unknownFile }
    [Environment]::SetEnvironmentVariable($homeVar, $oldHome, 'Process')
    [Environment]::SetEnvironmentVariable('NSISDIR', $oldNsisDir, 'Process')
    Remove-Item -LiteralPath $work -Recurse -Force
}
