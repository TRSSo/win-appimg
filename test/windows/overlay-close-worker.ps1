param([string] $ExpectedSid, [int] $Replica)
$ErrorActionPreference = 'Stop'
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = [Security.Principal.WindowsPrincipal]::new($identity)
if ($identity.User.Value -ne $ExpectedSid -or $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Expected the standard user.' }
Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Threading;
public static class CrossLayerProbe {
    public static long[] Run(string seed, string write, string read) {
        const string payload = "new upper child";
        if (seed.Length != 0 && File.ReadAllText(seed) != "lower parent")
            throw new InvalidDataException("Unexpected lower parent");
        var start = DateTime.UtcNow.Ticks;
        File.WriteAllText(write, payload);
        var readStart = DateTime.UtcNow.Ticks;
        long stop;
        int code = 0;
        try {
            if (File.ReadAllText(read) != payload) throw new InvalidDataException("Read data mismatch");
            stop = DateTime.UtcNow.Ticks;
        } catch (IOException e) when ((e.HResult & 0xffff) == 32) {
            stop = DateTime.UtcNow.Ticks;
            code = 32;
            Thread.Sleep(25);
            if (File.ReadAllText(read) != payload) throw new InvalidDataException("Backing read still failed after diagnostic recheck");
        }
        return new long[] {start, readStart, stop, code};
    }
}
'@
$bin = Join-Path ([Environment]::GetEnvironmentVariable('ProgramFiles(x86)')) 'WinFsp\bin'
$lower = Join-Path $env:TEMP 'dwarfs'
$upper = Join-Path $env:TEMP 'memfs'
$view = Join-Path $env:TEMP 'overlay'
$processes = [Collections.Generic.List[Diagnostics.Process]]::new()
function Start-Backing([string] $exe, [string[]] $argv) {
    $info = [Diagnostics.ProcessStartInfo]::new($exe)
    $info.WorkingDirectory = $env:TEMP
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    foreach ($a in $argv) { $info.ArgumentList.Add($a) }
    $proc = [Diagnostics.Process]::Start($info)
    $processes.Add($proc)
    return $proc
}
function Wait-Root([string] $path, $proc) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while ($clock.ElapsedMilliseconds -lt 15000 -and !$proc.HasExited) {
        try {
            $e = [IO.Directory]::EnumerateFileSystemEntries($path).GetEnumerator()
            try { $null = $e.MoveNext() } finally { $e.Dispose() }
            return
        } catch [IO.IOException] { Start-Sleep -Milliseconds 10 }
    }
    throw "Mount not ready: $path"
}
$records = [Collections.Generic.List[object]]::new()
try {
    $d = Start-Backing (Join-Path $bin 'dwarfs.exe') @((Join-Path $PSScriptRoot 'lower.dwarfs'), $lower, '-o', 'case_insensitive,uid=-1,gid=-1')
    Wait-Root $lower $d
    $m = Start-Backing (Join-Path $bin 'memfs-x64.exe') @('-i','-n','65536','-s','268435456','-m',$upper)
    Wait-Root $upper $m
    $o = Start-Backing (Join-Path $PSScriptRoot 'ovlfs.exe') @('-l',$lower,'-u',$upper,'-m',$view)
    Wait-Root $view $o
    $seed = Join-Path $view 'open-lookup\seed.txt'
    $outMounted = Join-Path $view 'open-lookup'
    $outUpper = Join-Path $upper 'open-lookup'
    # The first overlay write creates the previously absent backing parent.
    $null = [CrossLayerProbe]::Run($seed, (Join-Path $outMounted 'warm-overlay.txt'), (Join-Path $outUpper 'warm-overlay.txt'))
    $null = [CrossLayerProbe]::Run('', (Join-Path $outUpper 'warm-direct.txt'), (Join-Path $outUpper 'warm-direct.txt'))
    $same = 0; $cross = 0
    for ($i = 0; $i -lt 3200; $i++) {
        $modes = if (($i + $Replica) % 2 -eq 0) { @('overlay','direct') } else { @('direct','overlay') }
        foreach ($mode in $modes) {
            $leaf = "share-$mode-$i.txt"
            $path = Join-Path $outUpper $leaf
            $time = if ($mode -eq 'overlay') {
                [CrossLayerProbe]::Run($seed, (Join-Path $outMounted $leaf), $path)
            } else { [CrossLayerProbe]::Run('', $path, $path) }
            $records.Add(@{name=$leaf; mode=$mode; pid=$PID; overlay=$o.Id; start=$time[0]; read=$time[1]; stop=$time[2]; code=$time[3]})
            if ($time[3] -eq 32) {
                if ($mode -eq 'overlay') { $cross++ } else { $same++ }
            }
        }
    }
    if ([IO.Directory]::GetFiles((Join-Path $lower 'open-lookup')).Count -ne 1) { throw 'Lower changed.' }
    $records | ForEach-Object { $_ | ConvertTo-Json -Compress } | Set-Content -LiteralPath (Join-Path $PSScriptRoot 'share-attempts.jsonl') -Encoding utf8
    "DwarFS/MemFS, 3200 reads per arm: OverlayFS=$cross sharing violations, direct MemFS=$same." |
        Set-Content -LiteralPath (Join-Path $PSScriptRoot 'result.md')
} finally {
    for ($i = $processes.Count - 1; $i -ge 0; $i--) {
        $proc = $processes[$i]
        if (!$proc.HasExited) { $proc.Kill(); $null = $proc.WaitForExit(10000) }
        $proc.Dispose()
    }
}
