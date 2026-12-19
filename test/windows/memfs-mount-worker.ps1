param(
    [Parameter(Mandatory)][string] $ExpectedSid,
    [Parameter(Mandatory)][int] $Replica
)
$ErrorActionPreference = 'Stop'
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = [Security.Principal.WindowsPrincipal]::new($identity)
if ($identity.User.Value -ne $ExpectedSid -or $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Probe must run as the requested standard account.'
}
Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;
public static class MountIo {
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern uint GetFileAttributes(string path);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern SafeFileHandle CreateFile(string path, uint access, uint share, IntPtr sa,
        uint disposition, uint flags, IntPtr template);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    static extern uint GetFinalPathNameByHandle(SafeFileHandle h, StringBuilder path, uint size, uint flags);
    public static string NtName(string path) {
        using (var h = CreateFile(path, 0x80, 7, IntPtr.Zero, 3, 0x02000000, IntPtr.Zero)) {
            if (h.IsInvalid) return "";
            var sb = new StringBuilder(32768);
            var count = GetFinalPathNameByHandle(h, sb, (uint)sb.Capacity, 0x0a);
            return count > 0 && count < sb.Capacity ? sb.ToString() : "";
        }
    }
    public static double Run(string path, bool open, bool directory, bool missing, int count) {
        var sw = Stopwatch.StartNew();
        for (int i = 0; i < count; ++i) {
            bool success;
            int error;
            if (open) {
                uint flags = 0x40000000U | 0x00200000U | (directory ? 0x02000000U : 0U);
                using (var h = CreateFile(path, 0x80, 7, IntPtr.Zero, 3, flags, IntPtr.Zero)) {
                    success = !h.IsInvalid;
                    error = success ? 0 : Marshal.GetLastWin32Error();
                }
            } else {
                uint attr = GetFileAttributes(path);
                success = attr != uint.MaxValue;
                error = success ? 0 : Marshal.GetLastWin32Error();
                if (success && (((attr & 0x10) != 0) != directory)) throw new InvalidOperationException("Unexpected file type");
            }
            if ((!missing && !success) || (missing && (success || (error != 2 && error != 3))))
                throw new InvalidOperationException("Unexpected Win32 result", new Win32Exception(error));
        }
        return sw.Elapsed.TotalMilliseconds;
    }
}
'@
$root = $env:TEMP
$exe = Join-Path ([Environment]::GetEnvironmentVariable('ProgramFiles(x86)')) 'WinFsp\bin\memfs-x64.exe'
if (!(Test-Path -LiteralPath $exe -PathType Leaf)) { throw 'Bundled MemFS executable missing.' }
$ntfs = [IO.Directory]::CreateDirectory((Join-Path $root 'ntfs')).FullName
$ntfsLink = Join-Path $root 'ntfs-junction'
$null = New-Item -ItemType Junction -Path $ntfsLink -Target $ntfs
$dirMount = Join-Path $root 'memfs-mount'
$occupied = @(Get-PSDrive -PSProvider FileSystem | Select-Object -ExpandProperty Name)
$letter = @('O','P','Q','R','S') | Where-Object { $_ -notin $occupied } | Select-Object -First 1
if (!$letter) { throw 'No unused comparison drive letter.' }
$driveMount = "$($letter):\"
$windows = [Collections.Generic.List[object]]::new()
$count = 128
$results = [Collections.Generic.List[object]]::new()
function New-Fixture([string] $mount) {
    $plugins = [IO.Directory]::CreateDirectory(([IO.Path]::Combine($mount, 'plugins'))).FullName
    [IO.File]::WriteAllText((Join-Path $plugins 'fixture.txt'), 'same payload')
}
function Measure-Mount([string] $Mode, [string] $Mount) {
    if ([IO.File]::ReadAllText(([IO.Path]::Combine($Mount, 'plugins\fixture.txt'))) -ne 'same payload') { throw 'Fixture mismatch.' }
    $ntName = [MountIo]::NtName($Mount)
    $runs = @(
        @{ file = 'plugins'; kind = 'directory'; dir = $true; missing = $false }
        @{ file = 'plugins\fixture.txt'; kind = 'file'; dir = $false; missing = $false }
        @{ file = 'plugins\absent.dll'; kind = 'missing'; dir = $false; missing = $true }
    )
    foreach ($test in $runs) {
        $requested = '\\?\' + ([IO.Path]::Combine($Mount, $test.file))
        foreach ($op in @('attrs', 'open')) {
            $null = [MountIo]::Run($requested, ($op -eq 'open'), $test.dir, $test.missing, 2)
        }
        for ($round = 0; $round -lt 6; $round++) {
            $ops = if ($round % 2 -eq 0) { @('attrs', 'open') } else { @('open', 'attrs') }
            foreach ($op in $ops) {
                $from = [DateTime]::UtcNow.Ticks
                $ms = [MountIo]::Run($requested, ($op -eq 'open'), $test.dir, $test.missing, $count)
                $until = [DateTime]::UtcNow.Ticks
                $label = "$Mode-$($test.kind)-$op"
                $windows.Add(@{ mode=$label; round=$round+1; fromTicks=$from; untilTicks=$until; app=$PID; overlay=0; dwarfs=0; memfs=0; upper=$Mount; upperNt=$ntName; lower=''; lowerNt='' })
                $results.Add(@{ mode=$label; round=$round+1; calls=$count; ms=$ms })
            }
        }
    }
}
function Measure-Memfs([string] $Mode,[string] $Mount,[string] $Argument) {
    $info = [Diagnostics.ProcessStartInfo]::new($exe)
    $info.WorkingDirectory = $root
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    foreach ($arg in @('-i','-n','65536','-s','268435456','-m',$Argument)) { $info.ArgumentList.Add($arg) }
    $mem = [Diagnostics.Process]::Start($info)
    try {
        $deadline = [Diagnostics.Stopwatch]::StartNew()
        while ($true) {
            if ($mem.HasExited -or $deadline.Elapsed.TotalSeconds -gt 15) { throw "MemFS failed to mount $Mode." }
            try {
                $items = [IO.Directory]::EnumerateFileSystemEntries($Mount).GetEnumerator()
                try { $null = $items.MoveNext() } finally { $items.Dispose() }
                break
            } catch [System.IO.IOException] { Start-Sleep -Milliseconds 10 }
        }
        New-Fixture $Mount
        Measure-Mount $Mode $Mount
    } finally {
        if (!$mem.HasExited) { $mem.Kill(); $null = $mem.WaitForExit(10000) }
        $mem.Dispose()
    }
}
New-Fixture $ntfs
Measure-Mount 'ntfs-direct' $ntfs
Measure-Mount 'ntfs-junction' $ntfsLink
if ($Replica % 2 -eq 0) {
    Measure-Memfs 'memfs-drive' $driveMount "$($letter):"
    Measure-Memfs 'memfs-dir' $dirMount $dirMount
} else {
    Measure-Memfs 'memfs-dir' $dirMount $dirMount
    Measure-Memfs 'memfs-drive' $driveMount "$($letter):"
}
[IO.Directory]::Delete($ntfsLink)
$windows | ForEach-Object { $_ | ConvertTo-Json -Compress } | Set-Content -LiteralPath (Join-Path $PSScriptRoot 'trace-windows.jsonl') -Encoding utf8
foreach ($row in $results) { Write-Host ('MOUNTPROBE ' + ($row | ConvertTo-Json -Compress)) }
"Measured $($results.Count * $count) calls under a standard Windows account." | Set-Content -LiteralPath (Join-Path $PSScriptRoot 'result.md')
