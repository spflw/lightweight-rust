# Diagnostic only. Raw subprocess output is never written to a log or artifact.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateSet('darkmode','lightweight')][string] $Edition,
    [Parameter(Mandatory)][ValidateSet('ps51','ps7')][string] $HostMode,
    [Parameter(Mandatory)][ValidateSet('fixture','public')][string] $Mode,
    [Parameter(Mandatory)][string] $Scratch,
    [Parameter(Mandatory)][string] $ExpectedSid,
    [Parameter(Mandatory)][string] $ExpectedName
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$phase = 51
$utf8 = [Text.UTF8Encoding]::new($false, $true)
function Must([bool] $Value) { if (-not $Value) { throw 'Diagnostic assertion failed.' } }
function Refuse([scriptblock] $Run, [string] $Pattern) {
    try { & $Run | Out-Null } catch { Must ($_.Exception.Message -match $Pattern); return }
    throw 'Missing expected refusal.'
}

function Confirm-BoundedVersionOutput(
    [IO.Stream] $Out, [IO.Stream] $Err, [string] $Expected, [Diagnostics.Stopwatch] $Clock, [int] $Timeout
) {
    if ($Expected -cnotmatch '\A(?:darkmode|lightweight) 1\.0\.0\z') {
        throw 'Invalid expected version fixture.'
    }
    # Drain both pipes concurrently. At most 64 bytes plus one overflow
    # sentinel byte are read per pipe, even if a process never exits.
    $limit = 64
    $pipes = @(
        [pscustomobject] @{ Stream = $Out; Data = [byte[]]::new($limit + 1); Count = 0; Pending = $null; Ended = $false },
        [pscustomobject] @{ Stream = $Err; Data = [byte[]]::new($limit + 1); Count = 0; Pending = $null; Ended = $false }
    )
    foreach ($pipe in $pipes) {
        if ($Clock.ElapsedMilliseconds -ge $Timeout) { throw 'Version output deadline.' }
        $pipe.Pending = $pipe.Stream.ReadAsync($pipe.Data, 0, $pipe.Data.Length)
    }
    while ($true) {
        $ready = @($pipes | Where-Object { -not $_.Ended })
        if ($ready.Count -eq 0) { break }
        $remaining = $Timeout - $Clock.ElapsedMilliseconds
        if ($remaining -le 0) { throw 'Version output deadline.' }
        $tasks = [Threading.Tasks.Task[]] @($ready | ForEach-Object { $_.Pending })
        $which = [Threading.Tasks.Task]::WaitAny($tasks, [int] $remaining)
        if ($which -lt 0) { throw 'Version output deadline.' }
        $pipe = $ready[$which]
        $got = $pipe.Pending.GetAwaiter().GetResult()
        if ($got -eq 0) { $pipe.Ended = $true; continue }
        $pipe.Count += $got
        if ($pipe.Count -gt $limit) { throw 'Version output exceeded its bound.' }
        $pipe.Pending = $pipe.Stream.ReadAsync($pipe.Data, $pipe.Count, $pipe.Data.Length - $pipe.Count)
    }
    if ($pipes[1].Count -ne 0) { throw 'Unexpected version stderr.' }
    $ascii = [Text.Encoding]::ASCII.GetBytes($Expected)
    $outPipe = $pipes[0]
    if (($outPipe.Count -ne ($ascii.Length + 1) -and $outPipe.Count -ne ($ascii.Length + 2)) -or
        $outPipe.Data[$outPipe.Count - 1] -ne 10 -or
        ($outPipe.Count -eq ($ascii.Length + 2) -and $outPipe.Data[$ascii.Length] -ne 13)) {
        throw 'Unexpected version stdout.'
    }
    for ($i = 0; $i -lt $ascii.Length; $i++) {
        if ($outPipe.Data[$i] -ne $ascii[$i]) { throw 'Unexpected version stdout.' }
    }
}

function Run-PrivateProcess([string] $Program, [string[]] $Argv, [int] $Timeout = 105000, [switch] $ReadVersion) {
    $spec = [Diagnostics.ProcessStartInfo]::new()
    $spec.FileName = $Program
    $spec.WorkingDirectory = $Scratch
    $spec.UseShellExecute = $false
    $spec.RedirectStandardOutput = $true
    $spec.RedirectStandardError = $true
    $spec.RedirectStandardInput = $true
    $spec.Arguments = ($Argv | ForEach-Object {
        if ($_ -match '["\x00\r\n]') { throw 'Unexpected fixture argument.' }
        if ($_ -match '\s' -or $_ -eq '') { '"' + ($_ -replace '(\\+)$', '$1$1') + '"' } else { $_ }
    }) -join ' '
    if ($ReadVersion) {
        # The pinned live binary receives only system/profile values and its
        # own synthetic state path. This is not a network-egress restriction.
        Must ($Mode -ceq 'public' -and $HostMode -ceq 'ps7' -and $Argv.Count -eq 1 -and $Argv[0] -ceq '--version')
        $spec.EnvironmentVariables.Clear()
        foreach ($key in @('SystemRoot','SystemDrive','WINDIR','USERPROFILE','APPDATA','LOCALAPPDATA','TEMP','TMP')) {
            $value = [Environment]::GetEnvironmentVariable($key)
            if ($value) { $spec.EnvironmentVariables[$key] = $value }
        }
        $spec.EnvironmentVariables['PATH'] = Join-Path ([Environment]::GetFolderPath([Environment+SpecialFolder]::Windows)) 'System32'
        $spec.EnvironmentVariables['FREEHAND_HOME'] = $appHome
        $spec.EnvironmentVariables[($Edition.ToUpperInvariant() + '_HOME')] = $appHome
    }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $process = [Diagnostics.Process]::Start($spec)
    try {
        $process.StandardInput.Close()
        if ($ReadVersion) {
            Confirm-BoundedVersionOutput $process.StandardOutput.BaseStream $process.StandardError.BaseStream "$Edition 1.0.0" $clock $Timeout
            $remaining = $Timeout - $clock.ElapsedMilliseconds
            if ($remaining -le 0 -or -not $process.WaitForExit([int] $remaining)) { throw 'Version process deadline.' }
        } else {
            $stdout = $process.StandardOutput.BaseStream.CopyToAsync([IO.Stream]::Null, 4096)
            $stderr = $process.StandardError.BaseStream.CopyToAsync([IO.Stream]::Null, 4096)
            Must ($process.WaitForExit($Timeout))
            Must ($stdout.Wait(5000) -and $stderr.Wait(5000))
        }
        return $process.ExitCode
    } finally {
        if (-not $process.HasExited) {
            if ($PSVersionTable.PSVersion.Major -ge 7) { $process.Kill($true) } else { $process.Kill() }
            [void] $process.WaitForExit(10000)
        }
        $process.Dispose()
    }
}

# This diagnostic is read-only and runs only after the actual helper rejects a fixture token.
function Get-RefusedFixtureTokenCode {
    $whoMedium = 0
    try {
        $windows = [Environment]::GetFolderPath([Environment+SpecialFolder]::Windows)
        $whoami = Join-Path $windows 'System32\whoami.exe'
        $groups = & $whoami /groups /fo csv /nh 2>$null | Out-String
        if ($LASTEXITCODE -eq 0 -and $groups -cmatch '"S-1-16-8192"') { $whoMedium = 1 }
    } catch { }
    $elevation = 0; $integrity = 0; $id = $null; $buf = [IntPtr]::Zero
    try {
        $type = [FreeHand.Install.RawV5]
        $flags = [Reflection.BindingFlags]'Static, NonPublic'
        $query = $type.GetMethod('GetTokenInformation', $flags)
        $count = $type.GetMethod('GetSidSubAuthorityCount', $flags)
        $sub = $type.GetMethod('GetSidSubAuthority', $flags)
        $id = [Security.Principal.WindowsIdentity]::GetCurrent()
        $buf = [Runtime.InteropServices.Marshal]::AllocHGlobal(256)
        try {
            if (-not ('FreeHand.Fixture.RawV5Elevation4' -as [type])) {
                Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
[assembly: DefaultDllImportSearchPaths(DllImportSearchPath.System32)]
namespace FreeHand.Fixture {
    public static class RawV5Elevation4 {
        [DllImport("advapi32.dll", SetLastError = true)]
        [return: MarshalAs(UnmanagedType.Bool)]
        private static extern bool GetTokenInformation(IntPtr token, uint kind, IntPtr output,
            uint length, out uint used);
        public static int Describe(IntPtr token, IntPtr output) {
            uint used;
            if (!GetTokenInformation(token, 20, output, sizeof(uint), out used)) {
                // Capture here, before any other interop, and return a bounded class only.
                switch (Marshal.GetLastWin32Error()) {
                    case 24:
                    case 122: return 5; // buffer-size
                    case 87: return 6; // invalid-parameter
                    case 5: return 7; // access-denied
                    case 6: return 8; // invalid-handle
                    default: return 1; // query-failed, unspecified
                }
            }
            if (used != sizeof(uint)) return 2;
            return Marshal.ReadInt32(output) != 0 ? 3 : 4;
        }
    }
}
'@
            }
            $elevation = [FreeHand.Fixture.RawV5Elevation4]::Describe($id.Token, $buf)
        } catch { }
        try {
            [object[]] $argsIntegrity = @($id.Token, [int]25, $buf, [int]256, [int]0)
            if (-not [bool] $query.Invoke($null, $argsIntegrity)) { $integrity = 1 }
            else {
                $integrity = 2
                $used = [int] $argsIntegrity[4]
                if ($used -ge 16 -and $used -le 256) {
                    $sid = [Runtime.InteropServices.Marshal]::ReadIntPtr($buf)
                    $first = $buf.ToInt64(); $end = $first + $used; $at = $sid.ToInt64()
                    # Never dereference a diagnostically unexpected address.
                    if ($at -ge $first -and $at + 8 -le $end) {
                        [IntPtr] $countAt = $count.Invoke($null, @($sid))
                        if ($countAt.ToInt64() -eq $at + 1) {
                            $n = [int] [Runtime.InteropServices.Marshal]::ReadByte($countAt)
                            if ($n -gt 0 -and $n -le 15 -and $at + 8 + 4 * $n -le $end) {
                                [IntPtr] $ridAt = $sub.Invoke($null, @($sid, [uint32] ($n - 1)))
                                if ($ridAt.ToInt64() -eq $at + 8 + 4 * ($n - 1)) {
                                    if ([Runtime.InteropServices.Marshal]::ReadInt32($ridAt) -eq 0x2000) { $integrity = 4 }
                                    else { $integrity = 3 }
                                }
                            }
                        }
                    }
                }
            }
        } catch { }
    } catch { }
    finally {
        if ($buf -ne [IntPtr]::Zero) { [Runtime.InteropServices.Marshal]::FreeHGlobal($buf) }
        if ($id) { $id.Dispose() }
    }
    return [int] (1000 + 100 * $whoMedium + 10 * $elevation + $integrity)
}

# Replays only read operations after an unclassified denial on the legacy fixture.
# These observations cannot substitute for or satisfy the real helper's guard.
function Get-LegacyLocalPathDiagnostic([string] $Location) {
    try {
        $roots = [Collections.Generic.Stack[string]]::new()
        $part = [IO.DirectoryInfo]::new($Location)
        $drive = [IO.DriveInfo]::new([IO.Path]::GetPathRoot($Location))
        if ($drive.DriveType -ne [IO.DriveType]::Fixed -or $drive.DriveFormat -cne 'NTFS') { return 80 }
        while ($null -ne $part) { $roots.Push($part.FullName); $part = $part.Parent }
    } catch { return 80 }
    foreach ($ancestor in $roots) {
        try { Assert-PlainDirectory $ancestor } catch { return 81 }
        try { $acl = Microsoft.PowerShell.Security\Get-Acl -LiteralPath $ancestor }
        catch {
            # Legacy .NET Framework exposes this directly, without PowerShell's provider.
            # It is a read-only comparator, not an installer fallback.
            try {
                $sections = [Security.AccessControl.AccessControlSections] 'Owner, Access'
                $nativeAcl = [IO.Directory]::GetAccessControl($ancestor, $sections)
                $native = [Security.AccessControl.RawSecurityDescriptor]::new($nativeAcl.GetSecurityDescriptorBinaryForm(), 0)
                if ($null -ne $native.Owner -and $null -ne $native.DiscretionaryAcl) { return 82 }
            } catch { }
            return 83
        }
        try {
            $owner = $acl.GetOwner([Security.Principal.SecurityIdentifier])
            $descriptor = [Security.AccessControl.RawSecurityDescriptor]::new($acl.GetSecurityDescriptorBinaryForm(), 0)
            if ($null -eq $owner -or $null -eq $descriptor.DiscretionaryAcl) { return 84 }
        } catch { return 84 }
    }
    return 85
}

function Assert-ExactFile([string] $Path, $Pin) {
    $file = [IO.FileInfo]::new($Path)
    Must ($file.Exists -and $file.Length -eq $Pin.size)
    Must ((Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant() -ceq $Pin.sha256)
}
function Assert-InternetZone([string] $Path, [string] $Url) {
    $zone = Get-Content -LiteralPath $Path -Stream 'Zone.Identifier' -Raw
    Must ($zone -match '(?m)^ZoneId=3\r?$' -and
          $zone -match ('(?m)^HostUrl=' + [regex]::Escape($Url) + '\r?$'))
}

# In-memory HTTP stand-ins supply inert header bytes only. No second executable
# is run and no synthetic request can reach the filesystem or public network.
function Synthetic-Reply([byte[]] $Bytes) {
    $r = [Net.Http.HttpResponseMessage]::new([Net.HttpStatusCode]::OK)
    $r.Content = [Net.Http.ByteArrayContent]::new($Bytes)
    return $r
}
function Bytes-Pin([byte[]] $Bytes) {
    $m = [IO.MemoryStream]::new($Bytes)
    try { return @{ size = $Bytes.Length; sha256 = (Get-Sha256 $m) } } finally { $m.Dispose() }
}
function Synthetic-Asset([string] $Tag, [string] $Name, [byte[]] $Bytes) {
    $pair = Bytes-Pin $Bytes
    return @{
        name = $Name; state = 'uploaded'; size = $pair.size; digest = "sha256:$($pair.sha256)";
        browser_download_url = "$project/releases/download/$Tag/$Name"
    }
}
function New-SyntheticClient([string] $Tag) {
    $fixture = [pscustomobject] @{ Queue = [Collections.Queue]::new(); Calls = 0; BinaryPin = $null; LicensePin = $null; NoticePin = $null }
    $exe = [byte[]]::new(512)
    # Valid architecture/console header for the helper's format guard, but
    # zero sections/entry point: there is no executable program here.
    [BitConverter]::GetBytes([uint16]0x5a4d).CopyTo($exe, 0)
    [BitConverter]::GetBytes([uint32]64).CopyTo($exe, 60)
    [BitConverter]::GetBytes([uint32]0x4550).CopyTo($exe, 64)
    [BitConverter]::GetBytes([uint16]0x8664).CopyTo($exe, 68)
    [BitConverter]::GetBytes([uint16]240).CopyTo($exe, 84)
    [BitConverter]::GetBytes([uint16]2).CopyTo($exe, 86)
    [BitConverter]::GetBytes([uint16]0x20b).CopyTo($exe, 88)
    [BitConverter]::GetBytes([uint16]3).CopyTo($exe, 156)
    $exe[300] = [byte] ((Convert-StableVersion $Tag).Build % 255)
    $license = $utf8.GetBytes('synthetic diagnostic license')
    $notice = $utf8.GetBytes('synthetic diagnostic notices')
    $names = @("$edition-rust-$Tag-windows-x64.exe", $licenseName, $noticeName)
    $fixture.BinaryPin = Bytes-Pin $exe
    $fixture.LicensePin = Bytes-Pin $license
    $fixture.NoticePin = Bytes-Pin $notice
    $files = @{ LICENSE = $fixture.LicensePin }
    $files[$noticeName] = $fixture.NoticePin
    $body = @{ tag = $Tag; commit = ('f' * 40); files = $files } | ConvertTo-Json -Depth 4 -Compress
    $fakeSha = 'e' * 40
    $meta = @{ id = 102; url = "$apiBase/releases/102"; html_url = "$project/releases/tag/$Tag"; tag_name = $Tag;
               draft = $false; prerelease = $false; target_commitish = $fakeSha;
               assets = @((Synthetic-Asset $Tag $names[0] $exe)); body = "<!-- netcrawler-release-notices-v1 $body -->" }
    $ref = @{ ref = "refs/tags/$Tag"; object = @{type = 'commit'; sha = $fakeSha} }
    foreach ($bytes in @(,($utf8.GetBytes(($meta | ConvertTo-Json -Depth 6 -Compress))) +
                         ,($utf8.GetBytes(($ref | ConvertTo-Json -Depth 6 -Compress))) +
                         ,$exe + ,$license + ,$notice)) {
        $fixture.Queue.Enqueue((Synthetic-Reply $bytes))
    }
    $fixture | Add-Member -MemberType ScriptMethod Dispose -Value {
        while ($this.Queue.Count -gt 0) { $this.Queue.Dequeue().Dispose() }
    }
    return $fixture | Add-Member -PassThru -MemberType ScriptMethod SendAsync -Value {
        param($request, $option, $token)
        $this.Calls++
        if ($this.Queue.Count -eq 0) { throw 'Unexpected synthetic request.' }
        $task = [Threading.Tasks.TaskCompletionSource[Net.Http.HttpResponseMessage]]::new()
        $task.SetResult([Net.Http.HttpResponseMessage] $this.Queue.Dequeue())
        return $task.Task
    }
}

try {
    Must ([Environment]::Is64BitProcess -and
          (($HostMode -ceq 'ps51' -and $PSVersionTable.PSVersion.Major -eq 5 -and $PSVersionTable.PSVersion.Minor -eq 1) -or
           ($HostMode -ceq 'ps7' -and $PSVersionTable.PSVersion.Major -ge 7)))
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    try {
        $principal = [Security.Principal.WindowsPrincipal]::new($identity)
        Must ($identity.User.Value -ceq $ExpectedSid -and $identity.Name.EndsWith("\$ExpectedName", [StringComparison]::OrdinalIgnoreCase) -and
              $ExpectedName -cmatch '^fhraw[0-9a-f]{10}$' -and -not $identity.IsSystem -and
              -not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator))
    } finally { $identity.Dispose() }
    foreach ($name in @('GH_TOKEN','GITHUB_TOKEN','GITHUB_ACTIONS','RUNNER_TEMP','OPENAI_API_KEY','HTTPS_PROXY','HTTP_PROXY')) {
        Must ([string]::IsNullOrEmpty([Environment]::GetEnvironmentVariable($name)))
    }
    $profileDir = [Environment]::GetFolderPath([Environment+SpecialFolder]::UserProfile)
    $local = [Environment]::GetFolderPath([Environment+SpecialFolder]::LocalApplicationData)
    Must (([IO.Path]::GetFileName($profileDir)).StartsWith($ExpectedName, [StringComparison]::OrdinalIgnoreCase) -and
          [string]::Equals($local, [IO.Path]::Combine($profileDir, 'AppData', 'Local'), [StringComparison]::OrdinalIgnoreCase) -and
          [IO.Directory]::Exists($local))
    [Environment]::SetEnvironmentVariable('USERPROFILE', $profileDir)
    [Environment]::SetEnvironmentVariable('LOCALAPPDATA', $local)
    [Environment]::SetEnvironmentVariable('APPDATA', [Environment]::GetFolderPath([Environment+SpecialFolder]::ApplicationData))

    $phase = 52
    $allPins = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'raw-v5-release-pins.json') -Raw | ConvertFrom-Json
    $pins = $allPins.$Edition
    $tag = $allPins.tag
    Must ($tag -ceq 'v1.0.0' -and $pins.commit -cmatch '^[0-9a-f]{40}$')
    $helper = Join-Path $PSScriptRoot 'install.ps1'
    Must ((Get-FileHash -LiteralPath $helper -Algorithm SHA256).Hash.ToLowerInvariant() -ceq $pins.helperSha256)
    $source = $utf8.GetString([IO.File]::ReadAllBytes($helper))
    $tokens = $null; $errors = $null
    $ast = [Management.Automation.Language.Parser]::ParseInput($source, [ref] $tokens, [ref] $errors)
    Must ($errors.Count -eq 0)
    foreach ($statement in $ast.EndBlock.Statements) {
        if ($statement -is [Management.Automation.Language.FunctionDefinitionAst]) { . ([scriptblock]::Create($statement.Extent.Text)) }
    }
    $inactiveLine = '$reviewedWindowsFloor = ' + "''"
    Must (([regex]::Matches($source, [regex]::Escape($inactiveLine))).Count -eq 1)
    $activeLine = '$reviewedWindowsFloor = ' + "'$tag'"
    $activeScript = Join-Path $Scratch 'raw-v5-activated-fixture.ps1'
    Write-NewText $activeScript ($source.Replace($inactiveLine, $activeLine))
    $systemRoot = [Environment]::GetFolderPath([Environment+SpecialFolder]::Windows)
    $hostPath = if ($HostMode -ceq 'ps51') { Join-Path $PSHOME 'powershell.exe' } else { Join-Path $PSHOME 'pwsh.exe' }
    $appArgs = @('-NoLogo','-NoProfile','-NonInteractive','-File',$activeScript)
    Must ([IO.File]::Exists($hostPath))
    Must ((Run-PrivateProcess $hostPath @('-NoLogo','-NoProfile','-NonInteractive','-File',$helper,'-Yes') 15000) -eq 1)

    # On error only the fixed phase code reaches the parent. Never log the exception.
    $phase = 66
    try { $sid = Initialize-WindowsInstaller }
    catch {
        $message = [string] $_.Exception.Message
        if ($message.StartsWith('Unable to verify native Windows architecture;', [StringComparison]::Ordinal) -or
            $message.StartsWith('Unsupported native Windows architecture ', [StringComparison]::Ordinal) -or
            $message.StartsWith('This helper requires native Windows x64', [StringComparison]::Ordinal)) { $phase = 67 }
        elseif ($message -ceq 'Open a normal, non-administrator PowerShell window. This helper installs only for the current user.') {
            $phase = 68
            if ($Mode -ceq 'fixture') { $phase = Get-RefusedFixtureTokenCode }
        }
        throw
    }
    $phase = 69
    Must ($sid -ceq $ExpectedSid)
    $phase = 70
    try { $localCheck = Get-LocalInstallRoot $sid }
    catch {
        $message = [string] $_.Exception.Message
        if ($message -ceq 'LocalAppData or an ancestor has an unexpected owner or no protective ACL.') { $phase = 71 }
        elseif ($message -ceq 'LocalAppData has an unsupported access rule.' -or
                $message -ceq 'An unexpected principal can modify or replace a LocalAppData ancestor.') { $phase = 72 }
        elseif ($message -ceq 'The Windows LocalAppData known folder is not a local drive path.' -or
                $message -ceq 'Installation requires LocalAppData on a fixed NTFS volume.' -or
                $message.StartsWith('Refusing a linked or reparse path:', [StringComparison]::Ordinal) -or
                $message.StartsWith('Not an ordinary directory:', [StringComparison]::Ordinal)) { $phase = 73 }
        elseif ($Mode -ceq 'fixture' -and $HostMode -ceq 'ps51') { $phase = Get-LegacyLocalPathDiagnostic $local }
        throw
    }
    $phase = 74
    Must ([string]::Equals($localCheck, $local, [StringComparison]::OrdinalIgnoreCase))
    $repo = "$Edition-rust"
    $project = "https://github.com/spflw/$repo"
    $apiBase = "https://api.github.com/repos/spflw/$repo"
    $downloadBase = "$project/releases/download/$tag"
    $licenseName = 'LICENSE'; $noticeName = 'THIRD-PARTY-NOTICES-windows-x64.txt'; $exeName = "$Edition.exe"
    $vcPage = 'https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist/'
    $gitPage = 'https://gitforwindows.org/'
    $folder = [IO.Path]::Combine($local, "FreeHand-Portable-$Edition-rust-windows-x64")
    $program = Join-Path $folder $exeName
    Must (-not [IO.Directory]::Exists($folder))
    $other = if ($Edition -ceq 'darkmode') { 'lightweight' } else { 'darkmode' }
    $otherFolder = [IO.Path]::Combine($local, "FreeHand-Portable-$other-rust-windows-x64")
    $phase = 75
    New-PrivateInstallDirectory $otherFolder $sid
    $otherMarker = Join-Path $otherFolder 'unrelated.txt'
    Write-NewText $otherMarker 'protected other edition sentinel'
    $phase = 76
    $appHome = Join-Path $Scratch 'app-data-fixture'
    [void] [IO.Directory]::CreateDirectory([IO.Path]::Combine($appHome, 'sessions', 'test-session'))
    $sessionMarker = [IO.Path]::Combine($appHome, 'sessions', 'test-session', 'session.json')
    $settingsMarker = Join-Path $appHome 'settings.json'
    Write-NewText $sessionMarker '{"synthetic":"keep session"}'
    Write-NewText $settingsMarker '{"synthetic":"keep settings"}'
    [Environment]::SetEnvironmentVariable(($Edition.ToUpperInvariant() + '_HOME'), $appHome)
    [Environment]::SetEnvironmentVariable('FREEHAND_HOME', $appHome)

    $phase = 54
    Add-Type -AssemblyName System.Net.Http
    $receipts = New-ReleaseReceipts $tag
    $legalCommit = $pins.docsCommit
    $tagCommit = $pins.commit
    if ($Mode -ceq 'public') {
        Must ($legalCommit -cmatch '^[0-9a-f]{40}$')
        $expected = @($pins.binary,$pins.license,$pins.notice)
        $client = New-ReleaseClient
        try {
            $rel = Read-ReleaseJson $client "$apiBase/releases/tags/$tag"
            $latest = Read-ReleaseJson $client "$apiBase/releases/latest"
            Must ((Confirm-StableRelease $rel $tag) -ceq $tag -and (Confirm-StableRelease $latest $tag) -ceq $tag -and
                  $rel.id -eq $pins.releaseId -and $latest.id -eq $pins.releaseId -and
                  (Get-ReleaseTagCommit $client $tag) -ceq $tagCommit)
            foreach ($target in @($rel,$latest)) {
                $asset = Get-ReleaseAsset $target $receipts[0].Name $receipts[0].Maximum
                Must ($null -ne $asset -and $asset.size -eq $expected[0].size -and $asset.digest -ceq ('sha256:' + $expected[0].sha256))
                $legal = Get-PublishedNotices $target.body $tag
                Must ($legal.Commit -ceq $legalCommit)
                for ($i = 1; $i -lt $receipts.Count; $i++) {
                    $file = $legal.Files[$receipts[$i].Name]
                    Must ($file.Size -eq $expected[$i].size -and $file.Sha256 -ceq $expected[$i].sha256)
                }
            }
            $rawRoot = "https://raw.githubusercontent.com/spflw/$repo/$legalCommit"
            $docsUrls = @("$rawRoot/LICENSE", "$rawRoot/release-notices/$tag/$noticeName")
            for ($i = 0; $i -lt $docsUrls.Count; $i++) {
                $buffer = [IO.MemoryStream]::new()
                try {
                    $p = $expected[$i + 1]
                    Receive-ReleaseFile $client $docsUrls[$i] $buffer $receipts[$i + 1].Maximum $p.size -Documentation
                    $buffer.Position = 0
                    Must ((Get-Sha256 $buffer) -ceq $p.sha256)
                } finally { $buffer.Dispose() }
            }
        } finally { $client.Dispose() }
    } else {
        $tagCommit = 'e' * 40
        $legalCommit = 'f' * 40
    }
    $entry = [scriptblock]::Create("param([string] `$Version)`n" + ($ast.EndBlock.Statements[-1].Body.Statements.Extent.Text -join "`n"))
    $reviewedWindowsFloor = $tag
    $PrintTarget = $false; $Yes = $true
    $pretendNew = 'v1.0.1'
    if ($Mode -ceq 'fixture') {
        # The real native APIs are used even though the release is synthetic.
        # Do not initialize a public client or launch a synthetic binary.
        function New-ReleaseClient { return $fixture }
    }
    $rawRoot = "https://raw.githubusercontent.com/spflw/$repo/$legalCommit"
    $canonical = @("$downloadBase/$($receipts[0].Name)", "$rawRoot/LICENSE", "$rawRoot/release-notices/$tag/$noticeName")

    $phase = 55
    # Natural noninteractive refusal, followed by a contradictory unowned
    # folder. Neither should create a managed program or alter that sentinel.
    if ($Mode -ceq 'public') {
        Must ((Run-PrivateProcess $hostPath ($appArgs + @('-Version',$tag)) 15000) -eq 1)
    } else {
        $fixture = New-SyntheticClient $tag
        function Read-Host { return '' }
        $Yes = $false
        & $entry -Version $tag 6>$null
        Must ($fixture.Calls -eq 0)
        $Yes = $true
    }
    Must (-not [IO.Directory]::Exists($folder))
    New-PrivateInstallDirectory $folder $sid
    $sentinel = Join-Path $folder 'unowned.txt'
    Write-NewText $sentinel 'do not alter'
    if ($Mode -ceq 'public') {
        Must ((Run-PrivateProcess $hostPath ($appArgs + @('-Version',$tag,'-Yes')) 15000) -eq 1)
    } else {
        $blocked = $false
        try { & $entry -Version $tag 6>$null } catch { $blocked = $true }
        Must ($blocked -and $fixture.Calls -eq 0)
    }
    Must ([IO.File]::ReadAllText($sentinel) -ceq 'do not alter' -and [IO.Directory]::GetFileSystemEntries($folder).Count -eq 1)
    [IO.File]::Delete($sentinel)
    [IO.Directory]::Delete($folder, $false)

    $phase = 56
    if ($Mode -ceq 'public') {
        Must ((Run-PrivateProcess $hostPath ($appArgs + @('-Version',$tag,'-Yes')) 150000) -eq 0)
    } else {
        $fixture = New-SyntheticClient $tag
        $expected = @($fixture.BinaryPin,$fixture.LicensePin,$fixture.NoticePin)
        & $entry -Version $tag 6>$null
        Must ($fixture.Calls -eq 5)
    }
    $firstBinary = $expected[0]

    $phase = 57
    $gen = [IO.Path]::Combine($folder, 'generations', $tag)
    $record = Get-InstalledRelease $folder $sid
    Must ($record.tag -ceq $tag -and $record.commit -ceq $tagCommit -and $record.docs_commit -ceq $legalCommit)
    Assert-ExactFile $program $firstBinary
    Assert-InternetZone $program $canonical[0]
    Assert-ManagedObject $folder $sid -Directory
    for ($i = 0; $i -lt $receipts.Count; $i++) {
        $saved = Join-Path $gen $receipts[$i].LocalName
        Assert-ExactFile $saved $expected[$i]
        Assert-InternetZone $saved $canonical[$i]
    }

    $phase = 58
    if ($Mode -ceq 'public') { Must ((Run-PrivateProcess $program @('--version') 25000 -ReadVersion) -eq 0) }

    $phase = 59
    $timestamp = [IO.File]::GetLastWriteTimeUtc($program)
    $read = [IO.File]::Open($program, 'Open', 'Read', 'Read')
    try {
        if ($Mode -ceq 'public') { Must ((Run-PrivateProcess $hostPath ($appArgs + @('-Version',$tag,'-Yes')) 120000) -eq 0) }
        else { $fixture = New-SyntheticClient $tag; & $entry 6>$null; Must ($fixture.Calls -eq 2) }
    }
    finally { $read.Dispose() }
    Must ([IO.Directory]::GetDirectories([IO.Path]::Combine($folder,'generations')).Count -eq 1 -and
          [IO.File]::GetLastWriteTimeUtc($program) -eq $timestamp)
    Assert-ExactFile $program $firstBinary

    if ($Mode -ceq 'public') {
        # Online smoke stops after exact --version, no-op update and state checks.
        $phase = 65
        Must ([IO.File]::ReadAllText($sessionMarker) -ceq '{"synthetic":"keep session"}' -and
              [IO.File]::ReadAllText($settingsMarker) -ceq '{"synthetic":"keep settings"}' -and
              [IO.File]::ReadAllText($otherMarker) -ceq 'protected other edition sentinel')
        exit 0
    }

    $phase = 86
    $badAcl = Join-Path $Scratch 'unsafe-acl'
    if ($Mode -ceq 'fixture' -and $HostMode -ceq 'ps7') {
        # Create only the absent empty fixture, with the intended ACL already set.
        Assert-PlainDirectory $Scratch
        Must ($null -eq (Get-PlainAttributes $badAcl -MissingAllowed))
        $dir = [IO.DirectoryInfo]::new($badAcl)
        $security = [Security.AccessControl.DirectorySecurity]::new()
        $security.SetOwner([Security.Principal.SecurityIdentifier]::new($sid))
        $security.SetAccessRuleProtection($true, $false)
        $allow = [Security.AccessControl.AccessControlType]::Allow
        $inherit = [Security.AccessControl.InheritanceFlags]'ContainerInherit, ObjectInherit'
        $noInherit = [Security.AccessControl.InheritanceFlags]::None
        $propagate = [Security.AccessControl.PropagationFlags]::None
        foreach ($trusted in @($sid,'S-1-5-18','S-1-5-32-544')) {
            $trustSid = [Security.Principal.SecurityIdentifier]::new($trusted)
            $security.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
                $trustSid, [Security.AccessControl.FileSystemRights]::FullControl, $inherit, $propagate, $allow))
        }
        $builtinUsers = [Security.Principal.SecurityIdentifier]::new([Security.Principal.WellKnownSidType]::BuiltinUsersSid, $null)
        $read = [Security.AccessControl.FileSystemRights]::ReadAndExecute
        $security.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($builtinUsers,$read,$noInherit,$propagate,$allow))
        $phase = 94
        [IO.FileSystemAclExtensions]::Create($dir, $security)
        $phase = 95
        Assert-PlainDirectory $badAcl
        Must ([IO.Directory]::GetFileSystemEntries($badAcl).Count -eq 0)
        $sections = [Security.AccessControl.AccessControlSections]'Owner, Access'
        $actual = [IO.FileSystemAclExtensions]::GetAccessControl($dir, $sections)
        $owner = $actual.GetOwner([Security.Principal.SecurityIdentifier])
        Must ($null -ne $owner -and $owner.Value -ceq $sid -and $actual.AreAccessRulesProtected)
        $seen = 0
        $allowedRights = [int] $read -bor [int] [Security.AccessControl.FileSystemRights]::Synchronize
        foreach ($ace in $actual.GetAccessRules($true, $false, [Security.Principal.SecurityIdentifier])) {
            if ($ace.IdentityReference.Value -ceq $builtinUsers.Value) {
                $rights = [int] $ace.FileSystemRights
                Must ($ace.AccessControlType -eq $allow -and -not $ace.IsInherited -and
                      $ace.InheritanceFlags -eq $noInherit -and $ace.PropagationFlags -eq $propagate -and
                      ($rights -band [int] $read) -eq [int] $read -and
                      ($rights -band (-bnot $allowedRights)) -eq 0)
                $seen++
            }
        }
        Must ($seen -eq 1)
    } else {
        New-PrivateInstallDirectory $badAcl $sid
        $acl = Get-Acl -LiteralPath $badAcl
        $builtinUsers = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-545')
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($builtinUsers,'ReadAndExecute','Allow'))
        Set-Acl -LiteralPath $badAcl -AclObject $acl
    }
    $phase = 87
    Refuse { Assert-ManagedObject $badAcl $sid -Directory } 'shared|unknown'
    $phase = 88
    $pathTest = Join-Path $Scratch 'synthetic-path-test'
    New-PrivateInstallDirectory $pathTest $sid
    $sourceFile = Join-Path $pathTest 'file.txt'
    Write-NewText $sourceFile 'temporary data only'
    $hardlink = Join-Path $pathTest 'linked.txt'
    [void] (New-Item -ItemType HardLink -Path $hardlink -Target $sourceFile)
    $phase = 89
    try {
        Refuse { $tryOpen = Open-ManagedFile $sourceFile $sid; $tryOpen.Dispose() } 'linked|nonregular'
    } finally { [IO.File]::Delete($hardlink) }
    $phase = 90
    $j = Join-Path $Scratch 'synthetic-junction'
    $cmd = Join-Path $systemRoot 'System32\cmd.exe'
    Must ((Run-PrivateProcess $cmd @('/d','/c','mklink','/J',$j,$pathTest) 15000) -eq 0)
    $phase = 91
    try { Refuse { Get-PlainAttributes $j } 'reparse' } finally { [IO.Directory]::Delete($j, $false) }

    # Reuse the exact v5 entry statements and real native path/lock/ADS/swap
    # functions. Only the HTTP client is substituted beyond the live phase.
    function New-ReleaseClient { return $fixture }

    $phase = 61
    $fixture = New-SyntheticClient $pretendNew
    $lock = [IO.File]::Open([IO.Path]::Combine($folder,'.update.lock'), 'Open', 'Read', 'None')
    try { Refuse { & $entry -Version $pretendNew 6>$null } 'Cannot lock this owned install' }
    finally { $lock.Dispose() }
    Assert-ExactFile $program $firstBinary

    $phase = 62
    $fixture = New-SyntheticClient $pretendNew
    $read = [IO.File]::Open($program, 'Open', 'Read', 'Read')
    try { Refuse { & $entry -Version $pretendNew 6>$null } 'Could not safely replace the active' }
    finally { $read.Dispose() }
    Assert-ExactFile $program $firstBinary
    Must ([IO.Directory]::Exists([IO.Path]::Combine($folder, 'generations', $pretendNew)))

    $phase = 63
    $fixture = New-SyntheticClient $pretendNew
    & $entry -Version $pretendNew 6>$null
    $new = Get-InstalledRelease $folder $sid
    Must ($new.tag -ceq $pretendNew -and $fixture.Calls -eq 5 -and $new.rows[0].size -eq 512 -and
          [IO.Directory]::GetDirectories([IO.Path]::Combine($folder,'generations')).Count -eq 2)
    Assert-InternetZone $program "$project/releases/download/$pretendNew/$Edition-rust-$pretendNew-windows-x64.exe"
    Assert-ExactFile (Join-Path $gen $exeName) $firstBinary

    $phase = 64
    $fixture = New-SyntheticClient $tag
    Refuse { & $entry -Version $tag 6>$null } 'Refusing to downgrade'
    Must ($fixture.Calls -eq 0)
    Refuse { & $entry 6>$null } 'Refusing to downgrade'
    Must ($fixture.Calls -eq 1 -and (Get-InstalledRelease $folder $sid).tag -ceq $pretendNew)

    $phase = 65
    Must ([IO.File]::ReadAllText($sessionMarker) -ceq '{"synthetic":"keep session"}' -and
          [IO.File]::ReadAllText($settingsMarker) -ceq '{"synthetic":"keep settings"}' -and
          [IO.File]::ReadAllText($otherMarker) -ceq 'protected other edition sentinel')
    # No production cleanup or downgrade: all trial objects remain within the
    # disposable standard profile until retirement of the VM.
    exit 0
} catch { exit $phase }
