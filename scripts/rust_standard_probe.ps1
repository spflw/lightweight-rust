# Native installation and app smoke under the disposable, real standard account.
[CmdletBinding(DefaultParameterSetName='Installer')]
param(
    [Parameter(Mandatory)][ValidateSet('darkmode','lightweight')][string]$Edition,
    [Parameter(Mandatory)][string]$Binary,
    [Parameter(Mandatory, ParameterSetName='Installer')][string]$Setup,
    [Parameter(Mandatory)][string]$Bash,
    [Parameter(Mandatory)][string]$Python,
    [Parameter(Mandatory, ParameterSetName='Standalone')][switch]$StandaloneOnly,
    [Parameter(Mandatory)][string]$Scratch,
    [Parameter(Mandatory, ParameterSetName='Installer')][string]$Notices,
    [Parameter(Mandatory)][string]$ExpectedSid
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$phase = 40
$smokeDetail = 0
$setupDetail = 0
try {
    $userIdentity = [Security.Principal.WindowsIdentity]::GetCurrent()
    try {
        if ($userIdentity.User.Value -cne $ExpectedSid) { throw 'Unexpected disposable user SID.' }
    } finally { $userIdentity.Dispose() }
    $whoami = Join-Path $env:SystemRoot 'System32\whoami.exe'
    $groups = & $whoami /groups /fo csv /nh | Out-String
    if ($LASTEXITCODE -ne 0 -or $groups -notmatch '"S-1-5-32-545"' -or
        $groups -match '"S-1-5-32-544"' -or $groups -notmatch '"S-1-16-8192"') {
        throw 'Expected a standard Users token without Administrators membership and with medium integrity.'
    }
    if (Get-ChildItem Env: | Where-Object { $_.Name -match '^(GITHUB_|RUNNER_)' }) {
        throw 'The disposable account received the runner environment.'
    }
    $phase = 41
    $local = [Environment]::GetFolderPath([Environment+SpecialFolder]::LocalApplicationData)
    $programs = [Environment]::GetFolderPath([Environment+SpecialFolder]::Programs)
    $env:USERPROFILE = [Environment]::GetFolderPath([Environment+SpecialFolder]::UserProfile)
    $env:APPDATA = [Environment]::GetFolderPath([Environment+SpecialFolder]::ApplicationData)
    $env:LOCALAPPDATA = $local
    if (-not $local -or -not $programs -or -not $env:USERPROFILE) { throw 'Disposable profile folders are unavailable.' }

    $edition = $Edition.ToLowerInvariant()
    $title = if ($edition -eq 'darkmode') { 'Darkmode' } else { 'Lightweight' }
    $installDir = Join-Path $local "Programs\FreeHand\$title Rust"
    $installExe = Join-Path $installDir "$edition.exe"
    $uninstallExe = Join-Path $installDir 'Uninstall.exe'
    $shortcut = Join-Path $programs "FreeHand $title (Rust).lnk"
    $registry = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\FreeHand.$title.Rust"
    foreach ($path in @($installDir, $shortcut, $registry)) {
        if (Test-Path -LiteralPath $path) { throw 'The disposable account already has an application installation.' }
    }

    function Get-Sha256([string]$Path) {
        return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash
    }
    # The setup stub does not fork an uninstall worker. Launch the exact file
    # directly, rather than relying on ShellExecute in this fresh user's session.
    function Invoke-QuietSetup([string]$Path) {
        $script:setupDetail = 1
        if (-not [IO.Path]::IsPathFullyQualified($Path)) { throw 'Expected an absolute quiet setup input.' }
        $inputFile = [IO.File]::OpenRead($Path)
        try {
            if ($inputFile.Length -eq 0) { throw 'Quiet setup input is empty.' }
        } finally { $inputFile.Dispose() }

        $script:setupDetail = 2
        $startInfo = [System.Diagnostics.ProcessStartInfo]::new()
        $startInfo.FileName = $Path
        $startInfo.WorkingDirectory = $Scratch
        $startInfo.UseShellExecute = $false
        $startInfo.CreateNoWindow = $true
        $startInfo.RedirectStandardOutput = $true
        $startInfo.RedirectStandardError = $true
        $startInfo.ArgumentList.Add('/S')
        $process = $null
        try {
            try { $process = [System.Diagnostics.Process]::Start($startInfo) }
            catch {
                $cause = $_.Exception.GetBaseException()
                if ($cause -is [ComponentModel.Win32Exception]) {
                    switch ($cause.NativeErrorCode) {
                        { $_ -in @(2, 3) } { $script:setupDetail = 3; break }
                        5 { $script:setupDetail = 4; break }
                        740 { $script:setupDetail = 5; break }
                        { $_ -in @(126, 193, 216, 1114) } { $script:setupDetail = 6; break }
                    }
                }
                throw 'Could not start the exact quiet setup.'
            }
            if ($null -eq $process) { throw 'The quiet setup process was not created.' }
            $script:setupDetail = 8
            $stdout = $process.StandardOutput.BaseStream.CopyToAsync([IO.Stream]::Null, 4096)
            $stderr = $process.StandardError.BaseStream.CopyToAsync([IO.Stream]::Null, 4096)
            $script:setupDetail = 7
            if (-not $process.WaitForExit(60000)) { throw 'Quiet setup timed out.' }
            $script:setupDetail = 8
            if (-not $stdout.Wait(5000) -or -not $stderr.Wait(5000)) { throw 'Quiet setup output did not close.' }
            $result = $process.ExitCode
            if ($result -ne 0) {
                # Known NSIS defaults, Windows loader statuses and our fixed
                # script codes only. Do not retain or print process output.
                $script:setupDetail = switch ($result) {
                    1 { 10 }
                    2 { 11 }
                    { $_ -in @(-1073741515, -1073741701, -1073741502) } { 6 }
                    { $_ -ge 20 -and $_ -le 37 } { $_ }
                    default { 12 }
                }
                throw 'Quiet setup returned a failure.'
            }
            $script:setupDetail = 0
        } finally {
            if ($process) {
                try {
                    if (-not $process.HasExited) {
                        $process.Kill($true)
                        if (-not $process.WaitForExit(15000)) { throw 'Quiet setup did not stop.' }
                    }
                } catch {
                    $script:setupDetail = 9
                    throw 'Could not clean up the quiet setup process.'
                } finally { $process.Dispose() }
            }
        }
    }

    # Inspect only disposable fixture paths, no profile directories or raw ACLs.
    function Fixture-AclCode([string]$Path) {
        try {
            $item = Get-Item -LiteralPath $Path
            if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { return 2 }
            $acl = Get-Acl -LiteralPath $Path
            $raw = [Security.AccessControl.RawSecurityDescriptor]::new($acl.GetSecurityDescriptorBinaryForm(), 0)
            if ($null -eq $raw.Owner -or $raw.Owner.Value -cne $ExpectedSid) { return 1 }
            if ($null -eq $raw.DiscretionaryAcl) { return 2 }
            foreach ($ace in $raw.DiscretionaryAcl) {
                if (($ace.AceFlags -band [Security.AccessControl.AceFlags]::InheritOnly) -or
                    $ace.AceType -eq [Security.AccessControl.AceType]::AccessDenied) { continue }
                if ($ace.AceType -ne [Security.AccessControl.AceType]::AccessAllowed -or
                    $ace.SecurityIdentifier.Value -notin @($ExpectedSid, 'S-1-5-18', 'S-1-5-32-544')) {
                    return 2
                }
            }
            return 0
        } catch { return 3 }
    }

    function Require-SmokeInput([string]$Path, [int]$Detail) {
        $script:smokeDetail = $Detail
        if (-not [IO.Path]::IsPathFullyQualified($Path)) { throw 'Expected an absolute fixture input.' }
        $inputFile = [IO.File]::Open($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)
        try {
            if ($inputFile.Length -eq 0) { throw 'A required offline fixture input is empty.' }
        } finally { $inputFile.Dispose() }
    }

    function Invoke-SmokePython([string]$Interpreter, [string]$Working,
                                [string[]]$PythonArguments, [int]$TimeoutMillis) {
        $script:smokeDetail = 3009
        $startInfo = [System.Diagnostics.ProcessStartInfo]::new()
        $startInfo.FileName = $Interpreter
        $startInfo.WorkingDirectory = $Working
        $startInfo.UseShellExecute = $false
        $startInfo.CreateNoWindow = $true
        $startInfo.RedirectStandardOutput = $true
        $startInfo.RedirectStandardError = $true
        foreach ($arg in $PythonArguments) { $startInfo.ArgumentList.Add($arg) }
        $pythonProcess = $null
        try {
            try { $pythonProcess = [System.Diagnostics.Process]::Start($startInfo) }
            catch {
                $cause = $_.Exception.GetBaseException()
                if ($cause -is [ComponentModel.Win32Exception]) {
                    switch ($cause.NativeErrorCode) {
                        { $_ -in @(2, 3) } { $script:smokeDetail = 3007; break }
                        5 { $script:smokeDetail = 3008; break }
                    }
                }
                throw 'Could not start the exact offline Python.'
            }
            if ($null -eq $pythonProcess) { throw 'The offline Python process was not created.' }
            $script:smokeDetail = 3011
            $stdout = $pythonProcess.StandardOutput.BaseStream.CopyToAsync([IO.Stream]::Null, 4096)
            $stderr = $pythonProcess.StandardError.BaseStream.CopyToAsync([IO.Stream]::Null, 4096)
            $script:smokeDetail = 3010
            if (-not $pythonProcess.WaitForExit($TimeoutMillis)) { throw 'Offline Python timed out.' }
            $script:smokeDetail = 3011
            if (-not $stdout.Wait(5000) -or -not $stderr.Wait(5000)) { throw 'Offline Python output did not close.' }
            $result = $pythonProcess.ExitCode
            if ($result -in @(-1073741515, -1073741701, -1073741502)) {
                $script:smokeDetail = 3012
                throw 'Windows rejected the offline Python image or its required libraries.'
            }
            return $result
        } finally {
            if ($pythonProcess) {
                try {
                    if (-not $pythonProcess.HasExited) {
                        $pythonProcess.Kill($true)
                        if (-not $pythonProcess.WaitForExit(15000)) { throw 'Offline Python did not stop.' }
                    }
                } catch {
                    $script:smokeDetail = 3016
                    throw 'Could not clean up the offline Python process.'
                } finally { $pythonProcess.Dispose() }
            }
        }
    }

    function Run-OfflineApp([string]$Exe, [string]$Subdir) {
        # Use this protected, named-SID scratch DACL, not CPython's special
        # Owner Rights mode=0700 Windows temp DACL. The child creates the app's
        # home and session files itself with its real standard-user owner.
        $script:smokeDetail = 3001
        $fixture = Join-Path $Scratch $Subdir
        New-Item -ItemType Directory -Path $fixture | Out-Null
        $smokeScript = Join-Path $PSScriptRoot 'smoke-cli.py'
        $fixtureManifest = Join-Path (Split-Path $PSScriptRoot -Parent) 'rust/Cargo.toml'
        Require-SmokeInput $Exe 3002
        Require-SmokeInput $Bash 3003
        Require-SmokeInput $Python 3004
        Require-SmokeInput $smokeScript 3005
        Require-SmokeInput $fixtureManifest 3006
        $bootstrap = 'import sys, struct, json, ssl, subprocess, tempfile, tomllib; sys.exit(0 if sys.version_info[:3] == (3, 13, 17) and struct.calcsize("P") == 8 else 1)'
        $bootstrapExit = Invoke-SmokePython $Python $Scratch @('-I', '-B', '-c', $bootstrap) 10000
        if ($bootstrapExit -ne 0) {
            $script:smokeDetail = 3013
            throw 'The pinned Python native fixture did not initialize.'
        }
        $arguments = @('-I', '-B', $smokeScript, '--edition', $edition, '--expect-pe',
                       '--exe', $Exe, '--bash', $Bash, '--fixture-root', $fixture, '--ci-status')
        $result = Invoke-SmokePython $Python $Scratch $arguments 200000
        $script:smokeDetail = 0
        if ($result -ne 0) {
            # Check ACL evidence only after a failed test and never affect a passing run.
            if ($result -ge 64 -and $result -lt 208) {
                $script:smokeDetail = $result * 10
                $aclCode = 0
                if (($result - 64) % 8 -in @(3, 4)) {
                    $aclCode = Fixture-AclCode $fixture
                    $fixtureAppHome = Join-Path $fixture 'isolated-home'
                    if ($aclCode -eq 0) {
                        try {
                            if (Test-Path -LiteralPath $fixtureAppHome) {
                                $homeAcl = Fixture-AclCode $fixtureAppHome
                                $aclCode = if ($homeAcl -eq 0) { 8 } else { $homeAcl + 3 }
                            } else { $aclCode = 7 }
                        } catch { $aclCode = 6 }
                    }
                }
                $script:smokeDetail = $result * 10 + $aclCode
            } else {
                $script:smokeDetail = if ($result -eq 2) { 3014 } else { 3015 }
            }
            throw 'The offline executable smoke failed.'
        }
    }

    $phase = 42
    Run-OfflineApp $Binary 'standalone'
    if ($StandaloneOnly) { exit 0 }
    $configHome = Join-Path $Scratch 'private-app-home'
    $config = Join-Path $configHome 'config.json'
    $homeVar = $edition.ToUpperInvariant() + '_HOME'
    $unknownFile = Join-Path $installDir 'unrelated-fixture.txt'
    New-Item -ItemType Directory -Path $configHome | Out-Null
    [Environment]::SetEnvironmentVariable($homeVar, $configHome, 'Process')
    Set-Content -LiteralPath $config -Encoding ascii -Value '{"keep":"uninstaller fixture"}'
    $configDigest = Get-Sha256 $config
    $beganInstall = $false
    try {
        $phase = 43
        $beganInstall = $true
        Invoke-QuietSetup $Setup
        $phase = 44
        foreach ($path in @($installExe, $uninstallExe, $shortcut, $registry)) {
            if (-not (Test-Path -LiteralPath $path)) { throw 'Quiet install did not create an expected per-user entry.' }
        }
        if ((Get-ItemProperty -LiteralPath $registry).InstallLocation -ne $installDir) {
            throw 'The uninstall registration has the wrong per-user path.'
        }
        if ((Get-Sha256 $installExe) -ne (Get-Sha256 $Binary)) { throw 'Installed binary differs from the verified payload.' }
        $expectedNotices = Get-Content -LiteralPath $Notices -Raw | ConvertFrom-Json -AsHashtable
        foreach ($entry in @('LICENSE','THIRD_PARTY_NOTICES.md','RUST-THIRD-PARTY-NOTICES.txt','RUST-STANDARD-LIBRARY-COPYRIGHT.html','NSIS-COPYING.txt')) {
            if ((Get-Sha256 (Join-Path $installDir $entry)) -ne $expectedNotices[$entry]) {
                throw "Installed notice differs from the packaged input: $entry"
            }
        }
        $phase = 45
        Run-OfflineApp $installExe 'installed'
        Set-Content -LiteralPath $unknownFile -Encoding ascii -Value 'unrelated file preserved by uninstaller'
        $unknownDigest = Get-Sha256 $unknownFile
        $phase = 46
        $process = Start-Process -FilePath $uninstallExe -ArgumentList '/S' -Wait -PassThru
        if ($process.ExitCode -ne 0) { throw "Quiet standard-user uninstall exited $($process.ExitCode)." }
        foreach ($path in @($installExe, $uninstallExe, $shortcut, $registry)) {
            if (Test-Path -LiteralPath $path) { throw 'Quiet uninstall left an application-owned entry.' }
        }
        $phase = 47
        if ((Get-Sha256 $config) -ne $configDigest -or (Get-Sha256 $unknownFile) -ne $unknownDigest) {
            throw 'Uninstaller changed an unrelated file or synthetic user configuration.'
        }
        Remove-Item -LiteralPath $unknownFile
        [System.IO.Directory]::Delete($installDir)
    } finally {
        if ($beganInstall -and (Test-Path -LiteralPath $uninstallExe -PathType Leaf)) {
            try {
                Start-Process -FilePath $uninstallExe -ArgumentList '/S' -Wait | Out-Null
            } catch { Write-Warning 'Cleanup uninstall failed; this disposable user will be deleted.' }
        }
    }
} catch {
    if ($smokeDetail -ne 0 -and $phase -in @(42, 45)) {
        $base = if ($phase -eq 42) { 100000 } else { 200000 }
        exit ($base + $smokeDetail)
    }
    if ($setupDetail -ne 0 -and $phase -eq 43) { exit (300000 + $setupDetail) }
    exit $phase
}
exit 0
