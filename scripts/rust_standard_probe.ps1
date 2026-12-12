# Native installation and app smoke under the disposable, real standard account.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('darkmode','lightweight')][string]$Edition,
    [Parameter(Mandatory)][string]$Binary,
    [Parameter(Mandatory)][string]$Setup,
    [Parameter(Mandatory)][string]$Bash,
    [Parameter(Mandatory)][string]$Python,
    [Parameter(Mandatory)][string]$Scratch,
    [Parameter(Mandatory)][string]$Notices,
    [Parameter(Mandatory)][string]$ExpectedSid
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$phase = 40
$smokeDetail = 0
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

    function Run-OfflineApp([string]$Exe, [string]$Subdir) {
        # Use this protected, named-SID scratch DACL, not CPython's special
        # Owner Rights mode=0700 Windows temp DACL. The child creates the app's
        # home and session files itself with its real standard-user owner.
        $fixture = Join-Path $Scratch $Subdir
        New-Item -ItemType Directory -Path $fixture | Out-Null
        & $Python -I -B (Join-Path $PSScriptRoot 'smoke-cli.py') --edition $edition --expect-pe --exe $Exe --bash $Bash --fixture-root $fixture --ci-status
        $result = $LASTEXITCODE
        if ($result -ne 0) {
            # Check ACL evidence only after a failed test and never affect a passing run.
            if ($result -ge 64 -and $result -lt 208) {
                $aclCode = 0
                if (($result - 64) % 8 -in @(3, 4)) {
                    $aclCode = Fixture-AclCode $fixture
                    $home = Join-Path $fixture 'isolated-home'
                    if ($aclCode -eq 0) {
                        try {
                            if (Test-Path -LiteralPath $home) {
                                $homeAcl = Fixture-AclCode $home
                                $aclCode = if ($homeAcl -eq 0) { 8 } else { $homeAcl + 3 }
                            } else { $aclCode = 7 }
                        } catch { $aclCode = 6 }
                    }
                }
                $script:smokeDetail = $result * 10 + $aclCode
            }
            throw 'The offline executable smoke failed.'
        }
    }

    $phase = 42
    Run-OfflineApp $Binary 'standalone'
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
        $process = Start-Process -FilePath $Setup -ArgumentList '/S' -Wait -PassThru
        if ($process.ExitCode -ne 0) { throw "Quiet standard-user install exited $($process.ExitCode)." }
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
    exit $phase
}
exit 0
