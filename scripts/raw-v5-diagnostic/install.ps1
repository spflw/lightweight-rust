#requires -Version 5.1
<#
.SYNOPSIS
Install or update this standalone FreeHand Rust CLI for your Windows x64 account.
.DESCRIPTION
Default: the official repo's latest stable release. -Version vN.N.N selects one
exact stable release without allowing downgrades. -PrintTarget is offline.
-Yes approves the stated metadata/download and per-user update, nothing else.
No Setup, archives, elevation, PATH/profile edits, background task, or CLI launch.
#>
[CmdletBinding()]
param([string] $Version, [switch] $PrintTarget, [switch] $Yes)

Set-StrictMode -Version 3.0
$ErrorActionPreference = 'Stop'
$edition = 'lightweight'
$repo = "$edition-rust"
# Maintainer sets this floor only after the actual helper and release format
# have passed independent stock Windows acceptance. It is not a test result.
$reviewedWindowsFloor = ''
$project = "https://github.com/spflw/$repo"
$apiBase = "https://api.github.com/repos/spflw/$repo"
$licenseName = 'LICENSE'
$noticeName = 'THIRD-PARTY-NOTICES-windows-x64.txt'
$exeName = "$edition.exe"
$gitPage = 'https://gitforwindows.org/'
$vcPage = 'https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist/'

function Initialize-WindowsInstaller {
    if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
        throw 'This helper requires native Windows x64 (AMD64). Use the matching install.sh on a supported Unix system.'
    }
    if (-not ('FreeHand.Install.RawV5' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Collections.Generic;
using System.Globalization;
using System.Text.RegularExpressions;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;

[assembly: DefaultDllImportSearchPaths(DllImportSearchPath.System32)]

namespace FreeHand.Install {
    public sealed class NoticeFile {
        public readonly int Size;
        public readonly string Sha256;
        public NoticeFile(int size, string sha256) { Size = size; Sha256 = sha256; }
    }

    public sealed class NoticeMarker {
        public readonly string Commit;
        public readonly Dictionary<string, NoticeFile> Files;
        private NoticeMarker(string commit, Dictionary<string, NoticeFile> files) { Commit = commit; Files = files; }

        // Narrow data grammar only: disallows escapes, duplicate keys, arrays,
        // floating point, signs and unknown fields. Compatible with PS 5.1.
        private sealed class Reader {
            private readonly string text;
            private int index;
            internal Reader(string value) { text = value; }
            private char Peek() {
                while (index < text.Length && (text[index] == ' ' || text[index] == '\t')) index++;
                return index == text.Length ? '\0' : text[index];
            }
            private void Eat(char expected) {
                if (Peek() != expected) throw Bad();
                index++;
            }
            private string Text() {
                Eat('"');
                int start = index;
                while (index < text.Length && text[index] != '"') {
                    char c = text[index++];
                    if (!((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
                        (c >= '0' && c <= '9') || c == '.' || c == '_' || c == '-')) throw Bad();
                }
                if (index == start || index == text.Length) throw Bad();
                string value = text.Substring(start, index - start);
                index++;
                return value;
            }
            private int Number() {
                Peek();
                int start = index;
                while (index < text.Length && text[index] >= '0' && text[index] <= '9') index++;
                if (index == start || index - start > 9 || text[start] == '0') throw Bad();
                return Int32.Parse(text.Substring(start, index - start), CultureInfo.InvariantCulture);
            }
            internal Dictionary<string,object> Object(int depth) {
                if (depth > 2) throw Bad();
                var result = new Dictionary<string,object>(StringComparer.Ordinal);
                Eat('{');
                for (;;) {
                    if (result.Count > 4) throw Bad();
                    string key = Text();
                    if (result.ContainsKey(key)) throw Bad();
                    Eat(':');
                    char next = Peek();
                    if (next == '{') result.Add(key, Object(depth + 1));
                    else if (next == '"') result.Add(key, Text());
                    else result.Add(key, Number());
                    if (Peek() == '}') { Eat('}'); return result; }
                    Eat(',');
                }
            }
            internal void End() { if (Peek() != '\0' || index != text.Length) throw Bad(); }
        }

        private static InvalidDataException Bad() {
            return new InvalidDataException("Invalid or ambiguous official legal notice marker.");
        }
        private static T Field<T>(Dictionary<string,object> entries, string key) {
            object value;
            if (!entries.TryGetValue(key, out value) || !(value is T)) throw Bad();
            return (T)value;
        }
        public static NoticeMarker Parse(string body, string tag, string required) {
            if (body == null || body.Length > 1048576 ||
                Regex.Matches(body, @"<!--\s*netcrawler-release-notices-v1\b", RegexOptions.IgnoreCase | RegexOptions.CultureInvariant).Count != 1)
                throw Bad();
            var lines = Regex.Matches(body, @"(?m)^<!-- netcrawler-release-notices-v1 ([^\r\n]{1,8192}) -->\r?$");
            if (lines.Count != 1 || lines[0].Length > 8192) throw Bad();
            var reader = new Reader(lines[0].Groups[1].Value);
            var root = reader.Object(0);
            reader.End();
            if (root.Count != 3 || Field<string>(root, "tag") != tag) throw Bad();
            string commit = Field<string>(root, "commit");
            if (!Regex.IsMatch(commit, @"\A[0-9a-f]{40}\z")) throw Bad();
            var entries = Field<Dictionary<string,object>>(root, "files");
            var files = new Dictionary<string,NoticeFile>(StringComparer.Ordinal);
            foreach (var entry in entries) {
                int limit = 16 * 1024 * 1024;
                switch (entry.Key) {
                    case "LICENSE": limit = 2 * 1024 * 1024; break;
                    case "THIRD-PARTY-NOTICES-macos-arm64.txt":
                    case "THIRD-PARTY-NOTICES-linux-x86_64.txt":
                    case "THIRD-PARTY-NOTICES-windows-x64.txt": break;
                    default: throw Bad();
                }
                var item = entry.Value as Dictionary<string,object>;
                if (item == null || item.Count != 2) throw Bad();
                int size = Field<int>(item, "size");
                string sha = Field<string>(item, "sha256");
                if (size <= 0 || size > limit || !Regex.IsMatch(sha, @"\A[0-9a-f]{64}\z")) throw Bad();
                files.Add(entry.Key, new NoticeFile(size, sha));
            }
            if (!files.ContainsKey("LICENSE") || !files.ContainsKey(required)) throw Bad();
            return new NoticeMarker(commit, files);
        }
    }

    public static class RawV5 {
        [DllImport("kernel32.dll")] static extern IntPtr GetCurrentProcess();
        [DllImport("kernel32.dll", SetLastError = true)]
        static extern bool IsWow64Process2(IntPtr process, out ushort guest, out ushort native);

        [DllImport("advapi32.dll", SetLastError = true)]
        static extern bool GetTokenInformation(IntPtr token, int kind, IntPtr buffer, int size, out int used);
        [DllImport("advapi32.dll")] static extern IntPtr GetSidSubAuthorityCount(IntPtr sid);
        [DllImport("advapi32.dll")] static extern IntPtr GetSidSubAuthority(IntPtr sid, uint index);

        public static ushort NativeMachine() {
            ushort guest, native;
            if (!IsWow64Process2(GetCurrentProcess(), out guest, out native))
                throw new Win32Exception(Marshal.GetLastWin32Error());
            return native;
        }

        public static bool IsMediumUnelevated(IntPtr token) {
            IntPtr buffer = Marshal.AllocHGlobal(256);
            try {
                int used;
                if (!GetTokenInformation(token, 20, buffer, sizeof(uint), out used) || used != 4 ||
                    Marshal.ReadInt32(buffer) != 0) return false; // TokenElevation
                if (!GetTokenInformation(token, 25, buffer, 256, out used)) return false; // TokenIntegrityLevel
                IntPtr sid = Marshal.ReadIntPtr(buffer);
                if (sid == IntPtr.Zero) return false;
                byte count = Marshal.ReadByte(GetSidSubAuthorityCount(sid));
                return count != 0 && Marshal.ReadInt32(GetSidSubAuthority(sid, (uint)count - 1)) == 0x2000;
            } finally { Marshal.FreeHGlobal(buffer); }
        }

        [StructLayout(LayoutKind.Sequential)] struct SecurityAttributes {
            public int Length; public IntPtr Descriptor; public int Inherit;
        }
        [DllImport("advapi32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
        static extern bool ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string sddl, uint version, out IntPtr descriptor, IntPtr unused);
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
        static extern bool CreateDirectoryW(string path, ref SecurityAttributes attributes);
        [DllImport("kernel32.dll")] static extern IntPtr LocalFree(IntPtr pointer);

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
        static extern SafeFileHandle CreateFileW(string path, uint access, uint share,
            IntPtr attributes, uint disposition, uint flags, IntPtr template);
        public static void MarkInternetFile(string path, string canonicalUrl) {
            // Use the Win32 stream path, including on .NET Framework. No existing
            // stream is overwritten and no policy/security decision is modified.
            using (SafeFileHandle handle = CreateFileW(path + ":Zone.Identifier",
                0x40000000, 0, IntPtr.Zero, 1, 0x00200000, IntPtr.Zero)) {
                if (handle.IsInvalid) throw new Win32Exception(Marshal.GetLastWin32Error());
                byte[] mark = Encoding.ASCII.GetBytes("[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=" + canonicalUrl + "\r\n");
                using (FileStream stream = new FileStream(handle, FileAccess.Write)) {
                    stream.Write(mark, 0, mark.Length);
                }
            }
        }

        [StructLayout(LayoutKind.Sequential)] struct FileInfo {
            public uint Attributes;
            public System.Runtime.InteropServices.ComTypes.FILETIME Created, Accessed, Written;
            public uint Volume, HighSize, LowSize, Links, HighIndex, LowIndex;
        }
        [DllImport("kernel32.dll")] static extern uint GetFileType(SafeFileHandle file);
        [DllImport("kernel32.dll", SetLastError = true)]
        static extern bool GetFileInformationByHandle(SafeFileHandle file, out FileInfo info);
        public static bool IsUniqueDiskFile(SafeFileHandle handle) {
            FileInfo info;
            return GetFileType(handle) == 1 && GetFileInformationByHandle(handle, out info) &&
                info.Links == 1 && (info.Attributes & 0x410) == 0;
        }

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
        static extern bool MoveFileExW(string source, string destination, uint flags);
        public static void ReplaceProgram(string source, string destination) {
            // Same NTFS volume: replace by rename, never copy in place or
            // schedule a deferred reboot-time update. An OS lock fails closed.
            if (!MoveFileExW(source, destination, 0x9)) // REPLACE_EXISTING | WRITE_THROUGH
                throw new Win32Exception(Marshal.GetLastWin32Error());
        }

        public static void CreatePrivateDirectory(string path, string user) {
            // user is the OS token SID, not input or environment text.
            string sddl = "O:" + user + "D:P(A;OICI;FA;;;" + user +
                ")(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
            IntPtr descriptor;
            if (!ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl, 1, out descriptor, IntPtr.Zero))
                throw new Win32Exception(Marshal.GetLastWin32Error());
            try {
                SecurityAttributes attributes = new SecurityAttributes();
                attributes.Length = Marshal.SizeOf(typeof(SecurityAttributes));
                attributes.Descriptor = descriptor;
                if (!CreateDirectoryW(path, ref attributes))
                    throw new Win32Exception(Marshal.GetLastWin32Error());
            } finally { LocalFree(descriptor); }
        }
    }
}
'@
    }
    try { $machine = [FreeHand.Install.RawV5]::NativeMachine() }
    catch { throw 'Unable to verify native Windows architecture; this helper does not guess from environment variables.' }
    if ($machine -ne 0x8664) {
        throw ('Unsupported native Windows architecture 0x{0:x4}; only AMD64 is supported, not Arm64 emulation or x86 Windows.' -f $machine)
    }
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    try {
        $principal = [Security.Principal.WindowsPrincipal]::new($identity)
        if ($identity.IsSystem -or $identity.IsAnonymous -or $null -eq $identity.User -or
            $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator) -or
            -not [FreeHand.Install.RawV5]::IsMediumUnelevated($identity.Token)) {
            throw 'Open a normal, non-administrator PowerShell window. This helper installs only for the current user.'
        }
        return $identity.User.Value
    } finally { $identity.Dispose() }
}

function Get-PlainAttributes([string] $Path, [switch] $MissingAllowed) {
    try { $attrs = [IO.File]::GetAttributes($Path) }
    catch {
        $errorObject = $_.Exception.GetBaseException()
        if ($MissingAllowed -and ($errorObject -is [IO.FileNotFoundException] -or
            $errorObject -is [IO.DirectoryNotFoundException])) { return $null }
        throw
    }
    if (($attrs -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "Refusing a linked or reparse path: $Path"
    }
    return $attrs
}

function Assert-PlainDirectory([string] $Path) {
    if (((Get-PlainAttributes $Path) -band [IO.FileAttributes]::Directory) -eq 0) {
        throw "Not an ordinary directory: $Path"
    }
}

function Get-LocalInstallRoot([string] $UserSid) {
    $location = [Environment]::GetFolderPath([Environment+SpecialFolder]::LocalApplicationData)
    if ($location -cnotmatch '^[A-Za-z]:\\[^:]+$') {
        throw 'The Windows LocalAppData known folder is not a local drive path.'
    }
    $location = [IO.Path]::GetFullPath($location)
    $driveRoot = [IO.Path]::GetPathRoot($location)
    $drive = [IO.DriveInfo]::new($driveRoot)
    if ($drive.DriveType -ne [IO.DriveType]::Fixed -or $drive.DriveFormat -cne 'NTFS') {
        throw 'Installation requires LocalAppData on a fixed NTFS volume.'
    }

    $trusted = @($UserSid, 'S-1-5-18', 'S-1-5-32-544', 'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464')
    $danger = [Security.AccessControl.FileSystemRights] 'Delete, DeleteSubdirectoriesAndFiles, ChangePermissions, TakeOwnership, WriteAttributes, WriteExtendedAttributes'
    # Windows commonly allows ordinary users to add a child at the volume
    # root; that is not permission to replace a checked existing ancestor.
    $parents = [Collections.Generic.Stack[string]]::new()
    $part = [IO.DirectoryInfo]::new($location)
    while ($null -ne $part) { $parents.Push($part.FullName); $part = $part.Parent }
    foreach ($path in $parents) {
        Assert-PlainDirectory $path
        $acl = Get-Acl -LiteralPath $path
        $owner = $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value
        $descriptor = [Security.AccessControl.RawSecurityDescriptor]::new($acl.GetSecurityDescriptorBinaryForm(), 0)
        if ($trusted -cnotcontains $owner -or $null -eq $descriptor.DiscretionaryAcl) {
            throw 'LocalAppData or an ancestor has an unexpected owner or no protective ACL.'
        }
        foreach ($rule in $descriptor.DiscretionaryAcl) {
            if (($rule.AceFlags -band [Security.AccessControl.AceFlags]::InheritOnly) -ne 0 -or
                $rule.AceType -eq [Security.AccessControl.AceType]::AccessDenied) { continue }
            if ($rule -isnot [Security.AccessControl.CommonAce] -or $rule.AceType -ne [Security.AccessControl.AceType]::AccessAllowed) {
                throw 'LocalAppData has an unsupported access rule.'
            }
            if ($trusted -cnotcontains $rule.SecurityIdentifier.Value -and
                (([long] $rule.AccessMask -band ([long] $danger -bor 0x50000000L)) -ne 0)) {
                throw 'An unexpected principal can modify or replace a LocalAppData ancestor.'
            }
        }
    }
    return $location
}

function New-ReleaseClient {
    Add-Type -AssemblyName System.Net.Http
    $handler = [Net.Http.HttpClientHandler]::new()
    $handler.AllowAutoRedirect = $false
    $handler.UseCookies = $false
    $handler.UseProxy = $false
    $handler.UseDefaultCredentials = $false
    $handler.AutomaticDecompression = [Net.DecompressionMethods]::None
    try { $handler.SslProtocols = [Security.Authentication.SslProtocols]::Tls12 }
    catch {
        $handler.Dispose()
        throw 'TLS 1.2 requires Windows PowerShell with a supported .NET Framework (4.7.2 or newer), or PowerShell 7.'
    }
    $handler.MaxResponseHeadersLength = 64
    $client = [Net.Http.HttpClient]::new($handler)
    $client.DefaultRequestHeaders.UserAgent.ParseAdd('FreeHand-Windows-Installer/1.0')
    return $client
}

function Assert-SafeHttps([uri] $Uri) {
    if (-not $Uri.IsAbsoluteUri -or $Uri.Scheme -cne 'https' -or
        -not $Uri.IsDefaultPort -or $Uri.UserInfo -ne '' -or $Uri.Fragment -ne '') {
        throw 'Unexpected release download address.'
    }
}

function Get-AssetRedirect([uri] $Location) {
    Assert-SafeHttps $Location
    if ($Location.IdnHost -cne 'release-assets.githubusercontent.com' -or
        $Location.AbsolutePath -cnotmatch '^/github-production-release-asset/[0-9]+/[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$') {
        throw 'GitHub redirected the asset to an unapproved download address.'
    }
    return $Location
}

function Wait-Transfer([Threading.Tasks.Task] $Task, [Diagnostics.Stopwatch] $Clock, [int] $Timeout) {
    $left = [int] ($Timeout - $Clock.ElapsedMilliseconds)
    if ($left -le 0 -or -not $Task.Wait($left)) { throw 'Release request timed out.' }
    return ,($Task.GetAwaiter().GetResult())
}

function Receive-ReleaseFile($Client, [uri] $Uri, [IO.Stream] $Target, [long] $Maximum,
                             [long] $ExactBytes = -1, [switch] $Asset, [switch] $Documentation, [int] $Timeout = 90000) {
    Assert-SafeHttps $Uri
    $origin = if ($Asset) { 'github.com' } elseif ($Documentation) { 'raw.githubusercontent.com' } else { 'api.github.com' }
    if (($Asset -and $Documentation) -or $Uri.Query -ne '' -or $Uri.IdnHost -cne $origin) {
        throw 'Unexpected release request origin.'
    }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $cts = [Threading.CancellationTokenSource]::new($Timeout)
    $response = $null
    try {
        for ($hop = 0; $hop -le 1; $hop++) {
            $request = [Net.Http.HttpRequestMessage]::new([Net.Http.HttpMethod]::Get, $Uri)
            try {
                if (-not $Asset -and -not $Documentation) {
                    $request.Headers.Accept.ParseAdd('application/vnd.github+json')
                    $request.Headers.Add('X-GitHub-Api-Version', '2022-11-28')
                }
                $response = Wait-Transfer ($Client.SendAsync($request, [Net.Http.HttpCompletionOption]::ResponseHeadersRead, $cts.Token)) $clock $Timeout
            } finally { $request.Dispose() }
            $status = [int] $response.StatusCode
            if ($status -eq 200) { break }
            if ($Asset -and $hop -eq 0 -and $status -in 301, 302, 303, 307, 308 -and $null -ne $response.Headers.Location) {
                $Uri = Get-AssetRedirect $response.Headers.Location
                $response.Dispose()
                $response = $null
                continue
            }
            throw "Release request failed (HTTP $status)."
        }

        $length = $response.Content.Headers.ContentLength
        if (($null -ne $length -and ($length -gt $Maximum -or ($ExactBytes -ge 0 -and $length -ne $ExactBytes))) -or
            $response.Content.Headers.ContentEncoding.Count -ne 0) {
            throw 'Unexpected release response size or encoding.'
        }
        $inputStream = Wait-Transfer ($response.Content.ReadAsStreamAsync()) $clock $Timeout
        try {
            $buffer = [byte[]]::new(65536)
            $total = 0L
            while (($read = Wait-Transfer ($inputStream.ReadAsync($buffer, 0, $buffer.Length, $cts.Token)) $clock $Timeout) -gt 0) {
                $total += $read
                if ($total -gt $Maximum -or ($ExactBytes -ge 0 -and $total -gt $ExactBytes)) {
                    throw 'Release response exceeded its allowed size.'
                }
                $Target.Write($buffer, 0, $read)
            }
            if ($ExactBytes -ge 0 -and $total -ne $ExactBytes) { throw 'Release download was incomplete.' }
        } finally { $inputStream.Dispose() }
    } catch {
        # CDN Location may contain short-lived credentials. Do not echo it or
        # low-level HTTP exceptions that can include the full signed URL.
        if ($_.Exception.Message -cmatch '^((Unexpected release|Release request|Release response|Release download|GitHub redirected).*)$') { throw }
        throw 'Unable to read the exact release from GitHub securely.'
    } finally {
        try { $cts.Cancel() } finally {
            if ($null -ne $response) { $response.Dispose() }
            $cts.Dispose()
        }
    }
}

function Read-ReleaseJson($Client, [string] $Url) {
    $buffer = [IO.MemoryStream]::new()
    try {
        Receive-ReleaseFile $Client $Url $buffer 1MB -Timeout 20000
        return ([Text.UTF8Encoding]::new($false, $true).GetString($buffer.ToArray()) | ConvertFrom-Json)
    } finally { $buffer.Dispose() }
}

function Get-ReleaseTagCommit($Client, [string] $Tag) {
    $ref = Read-ReleaseJson $Client "$apiBase/git/ref/tags/$Tag"
    if ($ref.ref -cne "refs/tags/$Tag") { throw 'GitHub returned an unexpected release ref.' }
    $object = $ref.object
    if ($object.type -ceq 'tag' -and $object.sha -cmatch '^[0-9a-f]{40}$') {
        $tagObject = Read-ReleaseJson $Client "$apiBase/git/tags/$($object.sha)"
        if ($tagObject.sha -cne $object.sha -or $tagObject.tag -cne $Tag) { throw 'Unexpected release tag object.' }
        $object = $tagObject.object
    }
    if ($object.type -cne 'commit' -or $object.sha -cnotmatch '^[0-9a-f]{40}$') { throw 'The release has no verifiable tag commit.' }
    return $object.sha
}

function Get-ReleaseAsset($Release, [string] $Name, [long] $Max) {
    $matches = @($Release.assets | Where-Object { $_.name -ieq $Name })
    if ($matches.Count -eq 0) { return $null }
    if ($matches.Count -ne 1 -or $matches[0].name -isnot [string] -or $matches[0].name -cne $Name) { throw "Ambiguous release asset: $Name" }
    $asset = $matches[0]
    if ($asset.state -cne 'uploaded' -or $asset.browser_download_url -cne "$downloadBase/$Name" -or
        ($asset.size -isnot [int] -and $asset.size -isnot [long]) -or $asset.size -le 0 -or $asset.size -gt $Max -or
        $asset.digest -isnot [string] -or $asset.digest -cnotmatch '^sha256:[0-9a-f]{64}$') {
        throw "Unexpected metadata for the exact release asset: $Name"
    }
    return $asset
}

function Get-Sha256([IO.Stream] $Stream) {
    $algorithm = [Security.Cryptography.SHA256]::Create()
    try { return ([BitConverter]::ToString($algorithm.ComputeHash($Stream))).Replace('-', '').ToLowerInvariant() }
    finally { $algorithm.Dispose() }
}

function Get-PublishedNotices([string] $Body, [string] $Tag) {
    return [FreeHand.Install.NoticeMarker]::Parse($Body, $Tag, $noticeName)
}

function Confirm-RawConsolePe([IO.Stream] $Stream) {
    if ($Stream.Length -lt 256) { throw 'Published payload is not a Windows AMD64 program.' }
    $reader = [IO.BinaryReader]::new($Stream, [Text.Encoding]::ASCII, $true)
    try {
        $Stream.Position = 0
        if ($reader.ReadUInt16() -ne 0x5a4d) { throw 'Invalid Windows executable header.' }
        $Stream.Position = 60
        $offset = $reader.ReadUInt32()
        if ($offset -lt 64 -or $offset -gt $Stream.Length - 26) { throw 'Invalid Windows executable header offset.' }
        $Stream.Position = $offset
        if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne 0x8664) {
            throw 'Published binary is not native Windows AMD64.'
        }
        $Stream.Position = $offset + 20
        $optional = $reader.ReadUInt16()
        $flags = $reader.ReadUInt16()
        if ($optional -lt 112 -or $offset + 24 + $optional -gt $Stream.Length -or
            ($flags -band 2) -eq 0 -or ($flags -band 0x2000) -ne 0 -or $reader.ReadUInt16() -ne 0x20b) {
            throw 'Published binary is not an AMD64 PE32+ executable.'
        }
        $Stream.Position = $offset + 24 + 68
        if ($reader.ReadUInt16() -ne 3) { throw 'Published binary must use the Windows console subsystem.' }
    } finally { $reader.Dispose() }
}

function Write-InternetZone([string] $Path, [string] $CanonicalUrl) {
    # Preserve the Internet security zone for Windows/SmartScreen. Never unblock.
    [FreeHand.Install.RawV5]::MarkInternetFile($Path, $CanonicalUrl)
}

function New-PrivateInstallDirectory([string] $Path, [string] $UserSid) {
    [FreeHand.Install.RawV5]::CreatePrivateDirectory($Path, $UserSid)
}

function Save-ReviewedFile($Client, $Receipt, [string] $Work) {
    $url = $Receipt.Url
    $target = [IO.Path]::Combine($Work, $Receipt.LocalName)
    $writer = [IO.File]::Open($target, 'CreateNew', 'Write', 'None')
    try {
        if ($Receipt.Program) { Receive-ReleaseFile $Client $url $writer $Receipt.Maximum $Receipt.Pin.Size -Asset }
        else { Receive-ReleaseFile $Client $url $writer $Receipt.Maximum $Receipt.Pin.Size -Documentation }
    }
    finally { $writer.Dispose() }

    $reader = [IO.File]::Open($target, 'Open', 'Read', 'Read')
    try {
        if ((Get-Sha256 $reader) -cne $Receipt.Pin.Sha256) {
            throw "Downloaded file failed SHA-256 verification: $($Receipt.Name)"
        }
        if ($Receipt.Program) { Confirm-RawConsolePe $reader }
    } finally { $reader.Dispose() }
    Write-InternetZone $target $url
}

function Convert-StableVersion([string] $Tag) {
    if ($Tag -cnotmatch '\Av(?:0|[1-9][0-9]{0,8})\.(?:0|[1-9][0-9]{0,8})\.(?:0|[1-9][0-9]{0,8})\z') {
        throw 'Use an exact stable release version like v1.2.3.'
    }
    return [Version]::new($Tag.Substring(1))
}

function Confirm-StableRelease($Release, [string] $Requested) {
    [void] (Convert-StableVersion $Release.tag_name)
    if ($Release.draft -isnot [bool] -or $Release.draft -or $Release.prerelease -isnot [bool] -or $Release.prerelease -or
        ($Release.id -isnot [int] -and $Release.id -isnot [long]) -or $Release.id -le 0 -or
        $Release.url -cne "$apiBase/releases/$($Release.id)" -or
        $Release.html_url -cne "$project/releases/tag/$($Release.tag_name)" -or $Release.assets -isnot [array] -or
        ($Requested -and $Release.tag_name -cne $Requested)) {
        throw 'GitHub did not return the exact published stable release for this repository.'
    }
    return $Release.tag_name
}

function New-ReleaseReceipts([string] $Tag) {
    return @(
        @{ Name = "$edition-rust-$Tag-windows-x64.exe"; LocalName = $exeName; Maximum = 128MB; Program = $true },
        @{ Name = $licenseName; LocalName = $licenseName; Maximum = 2MB; Program = $false },
        @{ Name = $noticeName; LocalName = $noticeName; Maximum = 16MB; Program = $false }
    )
}

function Assert-ManagedObject([string] $Path, [string] $Sid, [switch] $Directory) {
    $attrs = Get-PlainAttributes $Path
    if ([bool] ($attrs -band [IO.FileAttributes]::Directory) -ne [bool] $Directory) { throw 'Unexpected type at an owned install path.' }
    $acl = Get-Acl -LiteralPath $Path
    $descriptor = [Security.AccessControl.RawSecurityDescriptor]::new($acl.GetSecurityDescriptorBinaryForm(), 0)
    if ($null -eq $descriptor.Owner -or $descriptor.Owner.Value -cne $Sid -or $null -eq $descriptor.DiscretionaryAcl) {
        throw 'Refusing to manage an install path without this user as its protected owner.'
    }
    $trusted = @($Sid, 'S-1-5-18', 'S-1-5-32-544')
    foreach ($rule in $descriptor.DiscretionaryAcl) {
        if (($rule.AceFlags -band [Security.AccessControl.AceFlags]::InheritOnly) -ne 0 -or
            $rule.AceType -eq [Security.AccessControl.AceType]::AccessDenied) { continue }
        if ($rule -isnot [Security.AccessControl.CommonAce] -or
            $rule.AceType -ne [Security.AccessControl.AceType]::AccessAllowed -or
            $trusted -cnotcontains $rule.SecurityIdentifier.Value) {
            throw 'Refusing to manage a shared or unknown install path.'
        }
    }
}

function Open-ManagedFile([string] $Path, [string] $Sid, [switch] $Exclusive) {
    Assert-ManagedObject $Path $Sid
    $share = if ($Exclusive) { [IO.FileShare]::None } else { [IO.FileShare]::Read }
    $stream = [IO.File]::Open($Path, 'Open', 'Read', $share)
    try {
        if (-not [FreeHand.Install.RawV5]::IsUniqueDiskFile($stream.SafeFileHandle)) {
            throw 'Refusing to use a linked or nonregular install file.'
        }
        return $stream
    } catch { $stream.Dispose(); throw }
}

function Read-ManagedText([string] $Path, [string] $Sid) {
    $stream = Open-ManagedFile $Path $Sid
    try {
        if ($stream.Length -le 0 -or $stream.Length -gt 8192) { throw 'Invalid local install receipt.' }
        $bytes = [byte[]]::new([int] $stream.Length)
        $reader = [IO.BinaryReader]::new($stream, [Text.Encoding]::UTF8, $true)
        try { $bytes = $reader.ReadBytes($bytes.Length) } finally { $reader.Dispose() }
        return [Text.UTF8Encoding]::new($false, $true).GetString($bytes)
    } finally { $stream.Dispose() }
}

function Write-NewText([string] $Path, [string] $Text) {
    $stream = [IO.File]::Open($Path, 'CreateNew', 'Write', 'None')
    try {
        $bytes = [Text.UTF8Encoding]::new($false).GetBytes($Text)
        $stream.Write($bytes, 0, $bytes.Length)
    } finally { $stream.Dispose() }
}

function Get-OwnerMarker([string] $Sid) {
    return "FreeHand-Raw-Windows-v2`nspflw/$repo`n$Sid`n"
}

function Assert-OwnedRoot([string] $Folder, [string] $Sid) {
    Assert-ManagedObject $Folder $Sid -Directory
    if ((Read-ManagedText ([IO.Path]::Combine($Folder, '.owner')) $Sid) -cne (Get-OwnerMarker $Sid)) {
        throw 'The existing destination is not owned by this edition. Nothing was changed.'
    }
    Assert-ManagedObject ([IO.Path]::Combine($Folder, 'generations')) $Sid -Directory
}

function Read-Generation([string] $Directory, [string] $Sid, [string] $Tag) {
    Assert-ManagedObject $Directory $Sid -Directory
    $record = Read-ManagedText ([IO.Path]::Combine($Directory, '.receipt')) $Sid | ConvertFrom-Json
    if ($record.repo -cne "spflw/$repo" -or $record.tag -cne $Tag -or
        $record.commit -cnotmatch '^[0-9a-f]{40}$' -or $record.docs_commit -cnotmatch '^[0-9a-f]{40}$' -or $record.rows -isnot [array] -or $record.rows.Count -ne 3) {
        throw 'An owned version has an invalid or foreign release receipt.'
    }
    $files = New-ReleaseReceipts $Tag
    for ($i = 0; $i -lt $files.Count; $i++) {
        $saved = $record.rows[$i]
        $file = $files[$i]
        if ($saved.name -cne $file.Name -or $saved.sha256 -cnotmatch '^[0-9a-f]{64}$' -or
            ($saved.size -isnot [int] -and $saved.size -isnot [long]) -or
            $saved.size -le 0 -or $saved.size -gt $file.Maximum) { throw 'An owned version has an invalid asset receipt.' }
    }
    return $record
}

function Confirm-GenerationFiles([string] $Folder, [string] $Sid, $Record) {
    $files = New-ReleaseReceipts $Record.tag
    for ($i = 0; $i -lt $files.Count; $i++) {
        $stream = Open-ManagedFile ([IO.Path]::Combine($Folder, $files[$i].LocalName)) $Sid
        try {
            if ($stream.Length -ne $Record.rows[$i].size -or (Get-Sha256 $stream) -cne $Record.rows[$i].sha256) {
                throw 'An existing managed generation changed. Nothing was overwritten.'
            }
        } finally { $stream.Dispose() }
    }
}

function Get-InstalledRelease([string] $Folder, [string] $Sid) {
    Assert-OwnedRoot $Folder $Sid
    $stable = Open-ManagedFile ([IO.Path]::Combine($Folder, $exeName)) $Sid
    try {
        $activeSize = $stable.Length
        if ($activeSize -le 0 -or $activeSize -gt 128MB) { throw 'The active file has an invalid program size.' }
        $activeSha = Get-Sha256 $stable
    } finally { $stable.Dispose() }
    $matched = $null
    $seen = 0
    foreach ($dir in [IO.Directory]::EnumerateDirectories([IO.Path]::Combine($Folder, 'generations'))) {
        if (++$seen -gt 200) { throw 'Too many saved generations to verify safely.' }
        $tag = [IO.Path]::GetFileName($dir)
        [void] (Convert-StableVersion $tag)
        $record = Read-Generation $dir $Sid $tag
        if ($record.rows[0].sha256 -ceq $activeSha -and $record.rows[0].size -eq $activeSize) {
            if ($null -ne $matched) { throw 'The active program matches multiple releases; nothing was overwritten.' }
            Confirm-GenerationFiles $dir $Sid $record
            $matched = $record
        }
    }
    if ($null -eq $matched) { throw 'The active program is not an owned release. Nothing was overwritten.' }
    return $matched
}

function Confirm-SameReceipt($Installed, [string] $Commit, [string] $DocsCommit, $Receipts) {
    if ($Installed.commit -cne $Commit -or $Installed.docs_commit -cne $DocsCommit) {
        throw 'The same release points to different source or legal documents; nothing was overwritten.'
    }
    for ($i = 0; $i -lt $Receipts.Count; $i++) {
        if ($Installed.rows[$i].sha256 -cne $Receipts[$i].Pin.Sha256 -or $Installed.rows[$i].size -ne $Receipts[$i].Pin.Size) {
            throw 'The same version has different published bytes. Nothing was overwritten.'
        }
    }
}

function Assert-CanAdvance($Installed, [Version] $Target, $Receipts) {
    if ($null -eq $Installed) { return }
    $current = Convert-StableVersion $Installed.tag
    if ($Target -lt $current) { throw "Refusing to downgrade the installed $($Installed.tag)." }
    if ($Target -gt $current -and $Installed.rows[0].sha256 -ceq $Receipts[0].Pin.Sha256) {
        throw 'The newer release reuses the installed program bytes. Cannot activate an ambiguous version.'
    }
}

function Assert-ProgramNotRunning([string] $Path) {
    foreach ($process in [Diagnostics.Process]::GetProcessesByName($edition)) {
        try {
            if ($process.HasExited) { continue }
            try { $image = $process.MainModule.FileName }
            catch {
                if ($process.HasExited) { continue }
                throw "Cannot verify a running $exeName process. Close it and retry."
            }
            if ([string]::Equals($image, $Path, [StringComparison]::OrdinalIgnoreCase)) {
                throw "Close the installed $exeName and retry. The update will not stop it for you."
            }
        } finally { $process.Dispose() }
    }
}

function Replace-ManagedProgram([string] $Source, [string] $Destination) {
    try { [FreeHand.Install.RawV5]::ReplaceProgram($Source, $Destination) }
    catch { throw "Could not safely replace the active $exeName. Close it if it is running and retry." }
}

function Copy-ActiveProgram([string] $From, [string] $To, $Receipt) {
    $source = [IO.File]::Open($From, 'Open', 'Read', 'Read')
    try {
        $destination = [IO.File]::Open($To, 'CreateNew', 'Write', 'None')
        try { $source.CopyTo($destination) } finally { $destination.Dispose() }
    } finally { $source.Dispose() }
    $verify = [IO.File]::OpenRead($To)
    try {
        if ($verify.Length -ne $Receipt.Pin.Size -or (Get-Sha256 $verify) -cne $Receipt.Pin.Sha256) {
            throw 'The staged active executable did not match the verified bytes.'
        }
    } finally { $verify.Dispose() }
    Write-InternetZone $To $Receipt.Url
}

function Remove-NewScratch([string] $Work, [string] $Tag, $Receipts) {
    # Never recursively remove anything or follow a reparse point.
    try {
        Assert-PlainDirectory $Work
        $parent = [IO.Path]::Combine($Work, 'generations')
        if ($null -ne (Get-PlainAttributes $parent -MissingAllowed)) {
            Assert-PlainDirectory $parent
            $gen = [IO.Path]::Combine($parent, $Tag)
            if ($null -ne (Get-PlainAttributes $gen -MissingAllowed)) {
                Assert-PlainDirectory $gen
                foreach ($name in @('.receipt') + @($Receipts | ForEach-Object { $_.LocalName })) {
                    $path = [IO.Path]::Combine($gen, $name)
                    $attrs = Get-PlainAttributes $path -MissingAllowed
                    if ($null -ne $attrs -and ($attrs -band [IO.FileAttributes]::Directory) -eq 0) { [IO.File]::Delete($path) }
                }
                [IO.Directory]::Delete($gen, $false)
            }
            [IO.Directory]::Delete($parent, $false)
        }
        foreach ($name in @('.owner', '.update.lock', $exeName)) {
            $path = [IO.Path]::Combine($Work, $name)
            $attrs = Get-PlainAttributes $path -MissingAllowed
            if ($null -ne $attrs -and ($attrs -band [IO.FileAttributes]::Directory) -eq 0) { [IO.File]::Delete($path) }
        }
        [IO.Directory]::Delete($Work, $false)
    } catch { Write-Warning "Temporary installer files were left untouched at $Work." }
}

function Show-InstalledGuide([string] $Folder, [string] $Tag) {
    $exe = [IO.Path]::Combine($Folder, $exeName).Replace("'", "''")
    Write-Host "From your project directory, run: & '$exe'"
    Write-Host "Optional version check: & '$exe' --version"
    Write-Host 'In the CLI, use /connect to add a model provider, then /models to choose a model.'
    Write-Host "Required Microsoft Visual C++ v14 Redistributable (x64): $vcPage"
    Write-Host "For shell tools, install Git for Windows (Git Bash) separately: $gitPage"
    Write-Host "Licenses for $Tag are under: $([IO.Path]::Combine($Folder, 'generations', $Tag))"
    Write-Host "To uninstall: close the CLI, then remove $exeName at: $Folder"
    Write-Host 'Remove the helper-only receipts, lock file and versioned program/license copies only if you recognize them.'
    Write-Host 'Remove folders only when empty. Settings, credentials and sessions are separate and will stay intact.'
}

try {
    $explicit = $PSBoundParameters.ContainsKey('Version')
    if ($explicit) { $requestedVersion = Convert-StableVersion $Version }
    $selection = if ($explicit) { "$project/releases/tag/$Version" } else { "$project/releases/latest" }
    $activeChannel = -not [string]::IsNullOrWhiteSpace($reviewedWindowsFloor)
    if ($PrintTarget) {
        Write-Output "Windows AMD64 target: $selection"
        if (-not $activeChannel) { Write-Output 'Automatic Windows installation is not enabled in this helper.' }
        return
    }
    if (-not $activeChannel) { throw 'Automatic Windows installation is not enabled pending native helper and release verification.' }
    $floor = Convert-StableVersion $reviewedWindowsFloor
    if ($explicit -and $requestedVersion -lt $floor) { throw 'That release predates the supported Windows release channel.' }

    $sid = Initialize-WindowsInstaller
    $root = Get-LocalInstallRoot $sid
    $final = [IO.Path]::Combine($root, "FreeHand-Portable-$edition-rust-windows-x64")
    $installed = $null
    if ($null -ne (Get-PlainAttributes $final -MissingAllowed)) {
        $installed = Get-InstalledRelease $final $sid
        if ($explicit -and $requestedVersion -lt (Convert-StableVersion $installed.tag)) {
            throw "Refusing to downgrade the installed $($installed.tag)."
        }
    }

    Write-Host "Official release: $selection"
    if ($null -ne $installed) { Write-Host "Current owned version: $($installed.tag)" }
    Write-Host "Contact GitHub anonymously for this repo's stable release and raw unsigned program, plus immutable repo license documents."
    Write-Host "Install or update only this edition: $final"
    Write-Host "Separate prerequisites: Microsoft Visual C++ v14 Redistributable (x64) $vcPage; Git Bash $gitPage"
    Write-Host 'No automatic CLI launch, elevation, PATH/profile changes, or prerequisite downloads.'
    if (-not $Yes -and (Read-Host 'Check GitHub and install or update this edition? [y/N]') -notmatch '^(y|yes)$') {
        Write-Host 'Cancelled. No network request was made and nothing was installed.'
        return
    }

    $client = New-ReleaseClient
    try {
        $endpoint = if ($explicit) { "$apiBase/releases/tags/$Version" } else { "$apiBase/releases/latest" }
        $release = Read-ReleaseJson $client $endpoint
        $tag = Confirm-StableRelease $release $Version
        $target = Convert-StableVersion $tag
        if ($target -lt $floor) { throw 'That release predates the supported Windows release channel.' }
        if ($null -ne $installed -and $target -lt (Convert-StableVersion $installed.tag)) { throw "Refusing to downgrade the installed $($installed.tag)." }
        $downloadBase = "$project/releases/download/$tag"
        $commit = Get-ReleaseTagCommit $client $tag
        if ($release.target_commitish -cmatch '^[0-9a-f]{40}$' -and $release.target_commitish -cne $commit) {
            throw 'The release source does not match the tag commit.'
        }
        $receipts = New-ReleaseReceipts $tag
        $asset = Get-ReleaseAsset $release $receipts[0].Name $receipts[0].Maximum
        if ($null -eq $asset) { throw "Missing exact published program: $($receipts[0].Name)" }
        $receipts[0].Pin = @{ Sha256 = $asset.digest.Substring(7); Size = $asset.size }
        $receipts[0].Url = "$downloadBase/$($receipts[0].Name)"
        if ($release.body -isnot [string]) { throw 'The release has no valid legal document marker.' }
        $legal = Get-PublishedNotices $release.body $tag
        $rawRoot = "https://raw.githubusercontent.com/spflw/$repo/$($legal.Commit)"
        $receipts[1].Pin = $legal.Files[$licenseName]
        $receipts[1].Url = "$rawRoot/LICENSE"
        $receipts[2].Pin = $legal.Files[$noticeName]
        $receipts[2].Url = "$rawRoot/release-notices/$tag/$noticeName"
        if ($null -ne $installed -and $installed.tag -ceq $tag) {
            Confirm-SameReceipt $installed $commit $legal.Commit $receipts
            Write-Host "Already up to date: $tag. No program files were downloaded."
            Show-InstalledGuide $final $tag
            return
        }
        Assert-CanAdvance $installed $target $receipts
        if ($null -ne $installed) { Assert-ProgramNotRunning ([IO.Path]::Combine($final, $exeName)) }

        $work = [IO.Path]::Combine($root, ".FreeHand-install-$([guid]::NewGuid().ToString('N'))")
        New-PrivateInstallDirectory $work $sid
        $published = $false
        $action = if ($null -eq $installed) { 'Installed' } else { 'Updated' }
        try {
            $stagedParent = [IO.Path]::Combine($work, 'generations')
            $staged = [IO.Path]::Combine($stagedParent, $tag)
            New-PrivateInstallDirectory $stagedParent $sid
            New-PrivateInstallDirectory $staged $sid
            foreach ($receipt in $receipts) { Save-ReviewedFile $client $receipt $staged }
            $rows = @($receipts | ForEach-Object { @{ name = $_.Name; size = $_.Pin.Size; sha256 = $_.Pin.Sha256 } })
            $record = @{ repo = "spflw/$repo"; tag = $tag; commit = $commit; docs_commit = $legal.Commit; rows = $rows } | ConvertTo-Json -Depth 4 -Compress
            Write-NewText ([IO.Path]::Combine($staged, '.receipt')) $record
            $candidate = [IO.Path]::Combine($work, $exeName)
            Copy-ActiveProgram ([IO.Path]::Combine($staged, $exeName)) $candidate $receipts[0]
            if ($null -eq $installed) {
                Write-NewText ([IO.Path]::Combine($work, '.owner')) (Get-OwnerMarker $sid)
                Write-NewText ([IO.Path]::Combine($work, '.update.lock')) ''
                [IO.Directory]::Move($work, $final)
                $published = $true
            } else {
                Assert-OwnedRoot $final $sid
                try { $lock = Open-ManagedFile ([IO.Path]::Combine($final, '.update.lock')) $sid -Exclusive }
                catch { throw 'Cannot lock this owned install for update. Close another helper or review the install folder and retry.' }
                try {
                    if ($lock.Length -ne 0) { throw 'Invalid managed install lock file.' }
                    $now = Get-InstalledRelease $final $sid
                    Assert-CanAdvance $now $target $receipts
                    if ($now.tag -ceq $tag) {
                        Confirm-SameReceipt $now $commit $legal.Commit $receipts
                        $action = 'Already up to date at'
                    } else {
                        $existingGen = [IO.Path]::Combine($final, 'generations', $tag)
                        if ($null -eq (Get-PlainAttributes $existingGen -MissingAllowed)) {
                            [IO.Directory]::Move($staged, $existingGen)
                        } else {
                            $existing = Read-Generation $existingGen $sid $tag
                            Confirm-SameReceipt $existing $commit $legal.Commit $receipts
                            Confirm-GenerationFiles $existingGen $sid $existing
                        }
                        $active = [IO.Path]::Combine($final, $exeName)
                        Assert-ProgramNotRunning $active
                        Replace-ManagedProgram $candidate $active
                    }
                } finally { $lock.Dispose() }
            }
        } finally { if (-not $published) { Remove-NewScratch $work $tag $receipts } }
        Write-Host "$action $tag for this Windows account."
        Show-InstalledGuide $final $tag
    } finally { $client.Dispose() }
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    [Console]::Error.WriteLine("Official releases: $project/releases")
    exit 1
}
