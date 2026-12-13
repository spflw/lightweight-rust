# Diagnostic only. Do not run on a workstation or a self-hosted runner.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('darkmode','lightweight')][string] $Edition,
    [Parameter(Mandatory)][ValidateSet('ps51','ps7')][string] $HostMode,
    [ValidateSet('fixture','public')][string] $Mode = 'fixture'
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -cne 'true' -or $env:RUNNER_ENVIRONMENT -cne 'github-hosted' -or
    $env:RUNNER_OS -cne 'Windows' -or $env:RUNNER_ARCH -ne 'X64' -or
    $env:GITHUB_REPOSITORY -cne "spflw/$Edition-rust" -or -not [Environment]::Is64BitProcess -or
    $PSVersionTable.PSVersion.Major -lt 7) {
    throw 'Only the reviewed GitHub-hosted Windows x64 Rust diagnostic may create this account.'
}
if ($Mode -ceq 'public' -and ($HostMode -cne 'ps7' -or
    $env:GITHUB_REF -cne 'refs/heads/windows-raw-v5-public-check' -or
    $env:GITHUB_EVENT_NAME -cne 'workflow_dispatch')) {
    throw 'Only the reviewed exact ref may run the native PowerShell 7 public smoke.'
}
$phases = @{
    51 = 'ordinary-token-and-bound-profile'
    52 = 'frozen-probe-input-and-helper'
    53 = 'native-private-profile-path'
    54 = 'pinned-release-or-fixture-preflight'
    55 = 'decline-and-unowned-no-clobber'
    56 = 'exact-program-or-inert-fixture-install'
    57 = 'program-byte-owner-and-zone'
    58 = 'public-program-native-version'
    59 = 'latest-current-no-replacement'
    60 = 'native-reparse-acl-and-hardlink-refusals'
    61 = 'concurrent-update-locked'
    62 = 'native-stable-executable-locked'
    63 = 'native-synthetic-upgrade'
    64 = 'explicit-and-latest-downgrade-refused'
    65 = 'owned-data-and-other-edition-preserved'
    66 = 'native-init-or-type-compile'
    67 = 'native-platform-or-machine'
    68 = 'native-medium-unelevated-token'
    69 = 'native-token-sid-match'
    70 = 'native-localappdata-check'
    71 = 'native-localappdata-owner-or-null-dacl'
    72 = 'native-localappdata-unsafe-or-unsupported-ace'
    73 = 'native-localappdata-volume-or-directory-type'
    74 = 'native-profile-path-match-and-target-absent'
    75 = 'native-private-other-edition-fixture'
    76 = 'native-private-scratch-fixture'
    80 = 'legacy-profile-volume-query'
    81 = 'legacy-profile-ancestor-attributes'
    82 = 'legacy-profile-provider-acl-failed-direct-readable'
    83 = 'legacy-profile-provider-and-direct-acl-unavailable'
    84 = 'legacy-profile-owner-or-descriptor-unreadable'
    85 = 'legacy-profile-read-replay-no-failure'
    86 = 'fixture-unsafe-acl-preparation'
    87 = 'fixture-unsafe-acl-refusal'
    88 = 'fixture-hardlink-preparation'
    89 = 'fixture-hardlink-refusal-or-cleanup'
    90 = 'fixture-junction-preparation'
    91 = 'fixture-junction-refusal-or-cleanup'
    94 = 'fixture-unsafe-acl-atomic-create'
    95 = 'fixture-unsafe-acl-on-disk-readback'
}
$stage = 'prepare-disposable-runner'
$nonce = [Guid]::NewGuid().ToString('N')
$name = 'fhraw' + $nonce.Substring(0, 10)
$systemRoot = [Environment]::GetFolderPath([Environment+SpecialFolder]::Windows)
$root = Join-Path ([IO.Path]::GetPathRoot($systemRoot)) ("FreeHandRawV5Probe-" + $nonce)
$source = Join-Path $root 'input'
$scratch = Join-Path $root 'scratch'
$icacls = Join-Path $systemRoot 'System32\icacls.exe'
$user = $null; $password = $null; $child = $null
$madeRoot = $false; $success = $false; $cleanupProblem = $false
function Restrict-Folder([string] $Path, [string] $Grant) {
    & $icacls $Path '/inheritance:r' '/grant:r' '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' $Grant 2>$null | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'Diagnostic folder ACL failed.' }
}

try {
    if (Test-Path -LiteralPath $root) { throw 'Diagnostic root already exists.' }
    $bytes = [Security.Cryptography.RandomNumberGenerator]::GetBytes(32)
    try { $password = ConvertTo-SecureString (([Convert]::ToBase64String($bytes)) + '!9FreeHand') -AsPlainText -Force }
    finally { [Array]::Clear($bytes, 0, $bytes.Length) }
    $stage = 'create-disposable-standard-account'
    $user = New-LocalUser -Name $name -Password $password -AccountExpires (Get-Date).AddHours(1) -Description 'Disposable hosted FreeHand raw helper diagnostic'
    $usersGroup = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-545')
    if (-not (Get-LocalGroupMember -SID $usersGroup | Where-Object { $_.SID -eq $user.SID })) {
        Add-LocalGroupMember -SID $usersGroup -Member $user
    }
    $sid = $user.SID.Value

    $stage = 'allocate-readonly-input-and-private-scratch'
    New-Item -ItemType Directory -Path $root | Out-Null
    $madeRoot = $true
    Restrict-Folder $root ("*" + $sid + ":(OI)(CI)RX")
    New-Item -ItemType Directory -Path $source, $scratch | Out-Null
    Restrict-Folder $scratch ("*" + $sid + ":(OI)(CI)M")
    foreach ($file in @('raw-v5-native-probe.ps1', 'raw-v5-release-pins.json', 'install.ps1')) {
        Copy-Item -LiteralPath (Join-Path $PSScriptRoot $file) -Destination (Join-Path $source $file)
    }

    $stage = 'start-nonadministrator-with-real-profile'
    $start = [Diagnostics.ProcessStartInfo]::new()
    $start.FileName = if ($HostMode -ceq 'ps51') { Join-Path $systemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe' }
                      else { Join-Path $PSHOME 'pwsh.exe' }
    $start.WorkingDirectory = $scratch
    $start.UseShellExecute = $false
    $start.LoadUserProfile = $true
    $start.UserName = $name
    $start.Domain = $env:COMPUTERNAME
    $start.Password = $password
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.Environment.Clear()
    foreach ($key in @('SystemRoot','SystemDrive','WINDIR','ComSpec','ProgramFiles','ProgramFiles(x86)','ProgramW6432','PATHEXT')) {
        $value = [Environment]::GetEnvironmentVariable($key)
        if ($value) { $start.Environment[$key] = $value }
    }
    $start.Environment['PATH'] = Join-Path $systemRoot 'System32'
    $start.Environment['TEMP'] = $scratch
    $start.Environment['TMP'] = $scratch
    foreach ($arg in @('-NoLogo','-NoProfile','-NonInteractive','-File',(Join-Path $source 'raw-v5-native-probe.ps1'),
                      '-Edition',$Edition,'-HostMode',$HostMode,'-Mode',$Mode,'-Scratch',$scratch,'-ExpectedSid',$sid,'-ExpectedName',$name)) {
        $start.ArgumentList.Add($arg)
    }
    $child = [Diagnostics.Process]::Start($start)
    $stage = 'bounded-standard-user-run'
    # Never retain raw user output, credentials, local paths, or signed CDN URLs.
    $outTask = $child.StandardOutput.BaseStream.CopyToAsync([IO.Stream]::Null, 4096)
    $errTask = $child.StandardError.BaseStream.CopyToAsync([IO.Stream]::Null, 4096)
    if (-not $child.WaitForExit(600000)) { throw 'Diagnostic timeout.' }
    $stage = 'bounded-output-drain'
    if (-not $outTask.Wait(5000) -or -not $errTask.Wait(5000)) { throw 'Diagnostic output drain failed.' }
    $stage = 'unexpected-child-result'
    $childCode = $child.ExitCode
    if ($phases.ContainsKey($childCode)) { $stage = $phases[$childCode] }
    elseif ($Mode -ceq 'fixture' -and $childCode -ge 1000 -and $childCode -le 1184) {
        $d = $childCode - 1000
        $w = [int] [Math]::Floor($d / 100)
        $e = [int] [Math]::Floor(($d % 100) / 10)
        $i = $d % 10
        $wLabels = @('medium-not-confirmed','medium-confirmed')
        $eLabels = @('unavailable','query-failed','size-unexpected','reported-elevated','unelevated','buffer-size','invalid-parameter','access-denied','invalid-handle')
        $iLabels = @('unavailable','query-failed','layout-unexpected','not-medium','medium')
        if ($w -lt $wLabels.Length -and $e -lt $eLabels.Length -and $i -lt $iLabels.Length) {
            $stage = "token-whoami-$($wLabels[$w])-elevation-$($eLabels[$e])-integrity-$($iLabels[$i])"
        }
    }
    $success = $childCode -eq 0
} catch { $success = $false }
finally {
    try {
        if ($child) {
            try {
                if (-not $child.HasExited) { $child.Kill($true); if (-not $child.WaitForExit(15000)) { $cleanupProblem = $true } }
            } finally { $child.Dispose() }
        }
    } catch { $cleanupProblem = $true }
    try { if ($user) { Remove-LocalUser -SID $user.SID } } catch { $cleanupProblem = $true }
    try {
        if ($password) { $password.Dispose() }
        # The runner retires the disposable writable profile/scratch. Elevated
        # cleanup never follows it. Remove only the exact copied read-only inputs.
        if ($madeRoot -and [IO.Directory]::Exists($source)) {
            foreach ($file in @('raw-v5-native-probe.ps1', 'raw-v5-release-pins.json', 'install.ps1')) {
                [IO.File]::Delete([IO.Path]::Combine($source, $file))
            }
            [IO.Directory]::Delete($source, $false)
        }
    } catch { $cleanupProblem = $true }
}

if ($cleanupProblem) { throw 'Raw helper Windows diagnostic: disposable-cleanup-failed' }
if (-not $success) { throw ("Raw helper Windows diagnostic failed ($Mode/$HostMode): $stage") }
Write-Output "Raw helper Windows hosted standard-user diagnostic passed ($Mode/$HostMode); no publication or upload."
