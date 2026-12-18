[CmdletBinding()]
param()
$ErrorActionPreference = 'Stop'
if ($env:RUNNER_ENVIRONMENT -ne 'github-hosted') { throw 'Tracing is restricted to disposable GitHub-hosted runners.' }
if (Get-Process -Name 'Procmon', 'Procmon64', 'Procmon64a' -ErrorAction SilentlyContinue) {
    throw 'A Process Monitor instance already exists; not attaching to it.'
}
$work = Join-Path $env:RUNNER_TEMP ('win-appimg-procmon-' + [guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $work
$archive = Join-Path $work 'ProcessMonitor.zip'
$pml = Join-Path $work 'capture.pml'
$csv = Join-Path $work 'capture.csv'
$log = Join-Path $work 'repeat.log'
$monitor = $null
$failure = $null
try {
    Invoke-WebRequest -Uri 'https://download.sysinternals.com/files/ProcessMonitor.zip' -OutFile $archive -TimeoutSec 90
    Expand-Archive -LiteralPath $archive -DestinationPath $work
    $exe = Join-Path $work 'Procmon64.exe'
    $signature = Get-AuthenticodeSignature -LiteralPath $exe
    if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Subject -notmatch 'CN=Microsoft Corporation(?:,|$)') {
        throw 'Process Monitor did not pass Microsoft Authenticode verification.'
    }
    $monitor = Start-Process -FilePath $exe -ArgumentList "/AcceptEula /Quiet /Minimized /BackingFile `"$pml`"" -PassThru
    $ready = Start-Process -FilePath $exe -ArgumentList '/AcceptEula /Quiet /WaitForIdle' -PassThru
    if (!$ready.WaitForExit(20000) -or $ready.ExitCode -ne 0) { throw 'Process Monitor failed to start.' }
    try {
        & "$PSScriptRoot/notepad-e2e.ps1" -Cli target/release/win-appimg-cli.exe -DependImage target/depend.dwarfs -CargoArtifacts "$env:RUNNER_TEMP/win-appimg-cargo.jsonl" -WriteTempRepeat *> $log
    } catch {
        $failure = $_
    } finally {
        $stop = Start-Process -FilePath $exe -ArgumentList '/Quiet /Terminate' -PassThru
        if (!$stop.WaitForExit(20000) -or !$monitor.WaitForExit(30000)) { throw 'Process Monitor failed to stop.' }
    }
    if (Test-Path -LiteralPath $log) { Get-Content -LiteralPath $log | Write-Host }
    $markers = @{}
    foreach ($line in (Select-String -LiteralPath $log -Pattern 'failure_pid=(\d+) at_ms=(\d+)')) {
        $match = $line.Matches[0]
        $markers[$match.Groups[1].Value] = [DateTimeOffset]::FromUnixTimeMilliseconds([long]$match.Groups[2].Value).LocalDateTime.TimeOfDay
    }
    if ($markers.Count -eq 0) {
        Write-Host 'PROC_TRACE no failed process creation to correlate'
    } else {
        $convert = Start-Process -FilePath $exe -ArgumentList "/AcceptEula /Quiet /OpenLog `"$pml`" /SaveAs `"$csv`"" -PassThru
        if (!$convert.WaitForExit(180000) -or !(Test-Path -LiteralPath $csv -PathType Leaf)) {
            throw 'Process Monitor did not export the trace.'
        }
        $seen = @{}
        Import-Csv -LiteralPath $csv | ForEach-Object {
            $event = $_
            if ($event.'Process Name' -eq 'write-temp.exe' -and $markers.ContainsKey($event.PID) -and
                $event.Operation -in 'CreateFile', 'QueryOpen', 'Load Image', 'CreateFileMapping', 'Process Create') {
                $parsed = [DateTime]::MinValue
                if ([DateTime]::TryParse($event.'Time of Day', [Globalization.CultureInfo]::GetCultureInfo('en-US'),
                        [Globalization.DateTimeStyles]::None, [ref]$parsed)) {
                    $delta = ($parsed.TimeOfDay - $markers[$event.PID]).TotalMilliseconds
                    if ($delta -gt 43200000) { $delta -= 86400000 }
                    if ($delta -lt -43200000) { $delta += 86400000 }
                    if ($delta -ge -250 -and $delta -le 12 -and [int]$seen[$event.PID] -lt 100) {
                        $leaf = [IO.Path]::GetFileName($event.Path)
                        $scope = if ($event.Path -match '\\win-appimg-e2e-[0-9a-f]+\\packages\\scratch\\trial-\d+\\') { 'fixture' } else { 'outside-fixture' }
                        # 不上传原始 ETL/PML/CSV，只输出应用文件名、状态及相对时间。
                        if ($leaf -notmatch '^[A-Za-z0-9_+.-]{1,80}\.(?:exe|dll|manifest|config|txt)$') { $leaf = '<redacted>' }
                        $status = if ($event.Result -match '^[A-Z0-9_ ()-]{1,60}$') { $event.Result } else { '<redacted>' }
                        $seen[$event.PID] = 1 + [int]$seen[$event.PID]
                        Write-Host ("PROC_TRACE pid={0} dt_ms={1:F3} {2} {3} {4} {5}" -f $event.PID, $delta, $event.Operation, $status, $scope, $leaf)
                    }
                }
            }
        }
        foreach ($launcherPid in $markers.Keys) { Write-Host "PROC_TRACE pid=$launcherPid matched=$([int]$seen[$launcherPid])" }
    }
    if ($failure) { throw $failure }
} finally {
    if ($monitor -and !$monitor.HasExited) {
        $null = Start-Process -FilePath $exe -ArgumentList '/Quiet /Terminate' -PassThru
        $null = $monitor.WaitForExit(30000)
    }
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
