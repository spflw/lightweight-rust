# Disposable GitHub-hosted runner fixture; no admin or account changes on a workstation.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('darkmode','lightweight')][string]$Edition,
    [Parameter(Mandatory)][string]$Binary,
    [Parameter(Mandatory)][string]$Setup,
    [Parameter(Mandatory)][string]$Bash,
    [Parameter(Mandatory)][string]$Payload
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -cne 'true' -or $env:RUNNER_ENVIRONMENT -cne 'github-hosted' -or
    $env:RUNNER_OS -cne 'Windows' -or $env:RUNNER_ARCH -ne 'X64' -or -not [Environment]::Is64BitProcess) {
    throw 'The disposable-account probe is only for GitHub-hosted Windows x64 jobs.'
}

# Adapted from the sibling Python standard-user fixture. The fresh local Users
# account can read only the copied test inputs and write its separate scratch.
$nonce = [Guid]::NewGuid().ToString('N')
$name = 'fhrust' + $nonce.Substring(0, 10)
$root = Join-Path ([IO.Path]::GetPathRoot($env:SystemRoot)) ("FreeHandRustProbe-" + $nonce)
$source = Join-Path $root 'input'
$scratch = Join-Path $root 'scratch'
$icacls = Join-Path $env:SystemRoot 'System32\icacls.exe'
$user = $null
$password = $null
$child = $null
$madeRoot = $false
$success = $false
$cleanupProblem = $false
$stage = 'prepare-disposable-account'
$childResults = @{
    '0' = 'standalone-install-resume-uninstall'
    '40' = 'verify-standard-user-token'
    '41' = 'load-disposable-profile'
    '42' = 'native-standalone-cli'
    '43' = 'quiet-standard-user-install'
    '44' = 'installed-payload-and-notices'
    '45' = 'native-installed-cli'
    '46' = 'quiet-standard-user-uninstall'
    '47' = 'preserve-user-data'
}

$smokeStages = @('input-paths', 'pe-header', 'workspace-version', 'fixture-root', 'fixture-environment', 'app-version', 'app-help', 'initial-connections', 'isolated-home', 'loopback-fixture', 'pinned-connection', 'first-turn', 'session-state', 'resume', 'request-contract', 'edition-tools', 'bash-canary', 'same-session')
$smokeKinds = @('assertion-or-unclassified', 'process-launch', 'deadline', 'access-denied', 'private-windows-path', 'unexpected-exit', 'windows-bash-job', 'loopback-not-reached')
$smokeAcls = @('acl-not-inspected', 'scratch-owner', 'scratch-dacl', 'scratch-acl-unreadable', 'home-owner', 'home-dacl', 'home-acl-unreadable', 'home-not-created', 'scratch-and-home-match')

$launchStages = @('create-smoke-fixture', 'unreadable-native-payload', 'unreadable-git-bash', 'unreadable-test-python', 'unreadable-smoke-script', 'unreadable-fixture-manifest', 'python-spawn-missing', 'python-spawn-denied', 'python-spawn-failed', 'python-deadline', 'python-output-drain', 'python-loader-rejected', 'python-version-or-stdlib-bootstrap', 'python-smoke-entry-arguments', 'python-unrecognized-smoke-exit', 'python-process-cleanup')

function Restrict-Folder([string]$Path, [string]$Grant) {
    & $icacls $Path '/inheritance:r' '/grant:r' '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' $Grant 2>$null |
        Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'Could not set the disposable probe directory permissions.' }
}

try {
    if (Test-Path -LiteralPath $root) { throw 'Probe path already exists.' }
    $stage = 'locate-pinned-test-python'
    $python = [IO.Path]::GetFullPath((Get-Command python.exe -CommandType Application).Source)
    if (-not [IO.File]::Exists($python)) { throw 'The test Python executable is unavailable.' }
    $knownBash = (Resolve-Path -LiteralPath $Bash).Path
    $bytes = [Security.Cryptography.RandomNumberGenerator]::GetBytes(32)
    try {
        # Never pass the temporary account password through a command or log.
        $password = ConvertTo-SecureString (([Convert]::ToBase64String($bytes)) + '!9FreeHand') -AsPlainText -Force
    } finally { [Array]::Clear($bytes, 0, $bytes.Length) }
    $user = New-LocalUser -Name $name -Password $password -AccountExpires (Get-Date).AddHours(1) -Description 'Disposable offline FreeHand CI probe'
    $sid = $user.SID.Value
    $usersGroup = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-545')
    if (-not (Get-LocalGroupMember -SID $usersGroup | Where-Object { $_.SID -eq $user.SID })) {
        Add-LocalGroupMember -SID $usersGroup -Member $user
    }

    $stage = 'stage-isolated-input-and-scratch'
    New-Item -ItemType Directory -Path $root | Out-Null
    $madeRoot = $true
    Restrict-Folder $root ("*" + $sid + ":(OI)(CI)RX")
    New-Item -ItemType Directory -Path $source, $scratch | Out-Null
    Restrict-Folder $scratch ("*" + $sid + ":(OI)(CI)M")
    $scripts = Join-Path $source 'scripts'
    $rust = Join-Path $source 'rust'
    New-Item -ItemType Directory -Path $scripts, $rust | Out-Null
    foreach ($file in @('smoke-cli.py', 'rust_standard_probe.ps1')) {
        Copy-Item -LiteralPath (Join-Path $PSScriptRoot $file) -Destination $scripts
    }
    Copy-Item -LiteralPath (Join-Path (Split-Path $PSScriptRoot -Parent) 'rust/Cargo.toml') -Destination $rust
    $original = Join-Path $source "$Edition.exe"
    $installer = Join-Path $source 'setup.exe'
    Copy-Item -LiteralPath $Binary -Destination $original
    Copy-Item -LiteralPath $Setup -Destination $installer
    $noticePath = Join-Path $source 'notices.json'
    $expectedNotices = [ordered]@{}
    foreach ($entry in @('LICENSE','THIRD_PARTY_NOTICES.md','RUST-THIRD-PARTY-NOTICES.txt','RUST-STANDARD-LIBRARY-COPYRIGHT.html','NSIS-COPYING.txt')) {
        $expectedNotices[$entry] = (Get-FileHash -LiteralPath (Join-Path $Payload $entry) -Algorithm SHA256).Hash
    }
    $expectedNotices | ConvertTo-Json -Compress | Set-Content -LiteralPath $noticePath -Encoding ascii

    $stage = 'launch-unprivileged-profile'
    $start = [System.Diagnostics.ProcessStartInfo]::new()
    $start.FileName = Join-Path $PSHOME 'pwsh.exe'
    $start.WorkingDirectory = $scratch
    $start.UseShellExecute = $false
    $start.LoadUserProfile = $true
    $start.UserName = $name
    $start.Domain = $env:COMPUTERNAME
    $start.Password = $password
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.Environment.Clear()
    foreach ($key in @('SystemRoot', 'SystemDrive', 'WINDIR', 'ComSpec', 'ProgramFiles',
                       'ProgramFiles(x86)', 'ProgramW6432', 'PATHEXT', 'PROCESSOR_ARCHITECTURE')) {
        $value = [Environment]::GetEnvironmentVariable($key)
        if ($value) { $start.Environment[$key] = $value }
    }
    $start.Environment['PATH'] = Join-Path $env:SystemRoot 'System32'
    $start.Environment['TEMP'] = $scratch
    $start.Environment['TMP'] = $scratch
    $start.Environment['NO_PROXY'] = '127.0.0.1,localhost'
    $start.Environment['PYTHONUTF8'] = '1'
    foreach ($arg in @('-NoLogo', '-NoProfile', '-NonInteractive', '-File', (Join-Path $scripts 'rust_standard_probe.ps1'),
                       '-Edition', $Edition, '-Binary', $original, '-Setup', $installer, '-Bash', $knownBash,
                       '-Python', $python, '-Scratch', $scratch, '-Notices', $noticePath, '-ExpectedSid', $sid)) {
        $start.ArgumentList.Add($arg)
    }
    $child = [System.Diagnostics.Process]::Start($start)
    $stage = 'run-bounded-offline-probe'
    # Never retain or print raw child output, temporary identities or paths.
    $outTask = $child.StandardOutput.BaseStream.CopyToAsync([System.IO.Stream]::Null, 4096)
    $errTask = $child.StandardError.BaseStream.CopyToAsync([System.IO.Stream]::Null, 4096)
    if (-not $child.WaitForExit(360000)) { throw 'Child timed out.' }
    $stage = 'bounded-output-drain'
    if (-not $outTask.Wait(5000) -or -not $errTask.Wait(5000)) { throw 'Output drain incomplete.' }
    $code = [string]$child.ExitCode
    $stage = 'unexpected-child-result'
    if ($childResults.ContainsKey($code)) { $stage = $childResults[$code] }
    $probe = $child.ExitCode
    $label = $null
    if ($probe -ge 100640 -and $probe -lt 102080) {
        $label = 'native-standalone-cli'
        $detail = $probe - 100000
    } elseif ($probe -ge 200640 -and $probe -lt 202080) {
        $label = 'native-installed-cli'
        $detail = $probe - 200000
    }
    if ($label) {
        $aclIndex = $detail % 10
        $ordinal = [int][Math]::Floor($detail / 10) - 64
        $kindIndex = $ordinal % 8
        $stepIndex = [int][Math]::Floor($ordinal / 8)
        if ($aclIndex -lt $smokeAcls.Count) {
            $stage = $label + ': ' + $smokeStages[$stepIndex] + '/' + $smokeKinds[$kindIndex] + '/' + $smokeAcls[$aclIndex]
        }
    }
    if ($probe -gt 103000 -and $probe -le (103000 + $launchStages.Count)) {
        $stage = 'native-standalone-cli: ' + $launchStages[$probe - 103001]
    } elseif ($probe -gt 203000 -and $probe -le (203000 + $launchStages.Count)) {
        $stage = 'native-installed-cli: ' + $launchStages[$probe - 203001]
    }
    $success = $code -ceq '0'
} catch {
    $success = $false
} finally {
    try {
        if ($child) {
            try {
                if (-not $child.HasExited) {
                    $child.Kill($true)
                    if (-not $child.WaitForExit(15000)) { $cleanupProblem = $true }
                }
            } finally { $child.Dispose() }
        }
    } catch { $cleanupProblem = $true }
    try {
        if ($user) { Remove-LocalUser -SID $user.SID }
    } catch { $cleanupProblem = $true }
    try {
        if ($password) { $password.Dispose() }
        # The disposable runner retires the user-writable profile/scratch.
        # The elevated harness never traverses either of those trees.
        if ($madeRoot -and (Test-Path -LiteralPath $source)) {
            Remove-Item -LiteralPath $source -Force -Recurse
        }
    } catch { $cleanupProblem = $true }
}
if ($cleanupProblem) { throw 'Windows standard-user probe: disposable-cleanup-failed' }
if (-not $success) { throw ('Windows standard-user probe failed: ' + $stage) }
Write-Output ('Windows standard-user probe passed: ' + $stage)
