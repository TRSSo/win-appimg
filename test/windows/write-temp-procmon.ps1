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
$traceState = @{ Monitor = $null; Stopped = $false }
$failure = $null
try {
    Invoke-WebRequest -Uri 'https://download.sysinternals.com/files/ProcessMonitor.zip' -OutFile $archive -TimeoutSec 90
    Expand-Archive -LiteralPath $archive -DestinationPath $work
    $exe = Join-Path $work 'Procmon64.exe'
    $signature = Get-AuthenticodeSignature -LiteralPath $exe
    if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Subject -notmatch 'CN=Microsoft Corporation(?:,|$)') {
        throw 'Process Monitor did not pass Microsoft Authenticode verification.'
    }
    $aroundWorker = {
        param($phase)
        if ($phase -eq 'start') {
            $traceState.Monitor = Start-Process -FilePath $exe -ArgumentList "/AcceptEula /Quiet /Minimized /BackingFile `"$pml`"" -PassThru
            $ready = Start-Process -FilePath $exe -ArgumentList '/AcceptEula /Quiet /WaitForIdle' -PassThru
            if (!$ready.WaitForExit(20000) -or $ready.ExitCode -ne 0) { throw 'Process Monitor failed to start.' }
        } else {
            $stop = Start-Process -FilePath $exe -ArgumentList '/Quiet /Terminate' -PassThru
            if (!$stop.WaitForExit(20000) -or !$traceState.Monitor.WaitForExit(30000)) { throw 'Process Monitor failed to stop.' }
            $traceState.Stopped = $true
        }
    }.GetNewClosure()
    try {
        & "$PSScriptRoot/notepad-e2e.ps1" -Cli target/release/win-appimg-cli.exe -DependImage target/depend.dwarfs -CargoArtifacts "$env:RUNNER_TEMP/win-appimg-cargo.jsonl" -WriteTempRepeat -AroundRepeatWorker $aroundWorker *> $log
    } catch {
        $failure = $_
    }
    if (Test-Path -LiteralPath $log) { Get-Content -LiteralPath $log | Write-Host }
    $markers = @{}
    foreach ($line in (Select-String -LiteralPath $log -Pattern 'failure_pid=(\d+) at_ms=(\d+)')) {
        $match = $line.Matches[0]
        $markers[$match.Groups[1].Value] = [DateTimeOffset]::FromUnixTimeMilliseconds([long]$match.Groups[2].Value).LocalDateTime.TimeOfDay
    }
    if (!$traceState.Stopped) {
        Write-Host 'PROC_TRACE worker capture did not complete'
    } else {
        $pmlBytes = (Get-Item -LiteralPath $pml).Length
        Write-Host "PROC_TRACE pml_bytes=$pmlBytes failures=$($markers.Count)"
        $convert = Start-Process -FilePath $exe -ArgumentList "/AcceptEula /Quiet /Minimized /NoConnect /OpenLog `"$pml`" /SaveAs `"$csv`"" -PassThru
        if (!$convert.WaitForExit(300000)) {
            $convert.Kill()
            throw 'Process Monitor CSV export timed out after 300 seconds.'
        }
        if ($convert.ExitCode -ne 0 -or !(Test-Path -LiteralPath $csv -PathType Leaf)) {
            throw "Process Monitor could not export capture (exit $($convert.ExitCode))."
        }
        $csvBytes = (Get-Item -LiteralPath $csv).Length
        $header = Get-Content -LiteralPath $csv -TotalCount 1
        if ($csvBytes -lt 100 -or $header -notmatch 'Time of Day.*Process Name.*PID.*Operation') {
            throw 'Process Monitor CSV has no usable header or data.'
        }
        Write-Host "PROC_TRACE csv_bytes=$csvBytes"
        if ($markers.Count -eq 0) {
            Write-Host 'PROC_TRACE no failed process creation to correlate'
            if ($failure) { throw $failure }
            return
        }
        $seen = @{}
        # Parse only rows for the failed launcher, not every CSV object on the runner.
        $pidPattern = ($markers.Keys | ForEach-Object { [regex]::Escape($_) }) -join '|'
        $linePattern = '^(?:"[^"]*"|[^,]*),"?(?i:write-temp[.]exe)"?,"?(?:' + $pidPattern + ')"?,'
        $headings = @($header.TrimStart([char]0xfeff).Split(',') | ForEach-Object { $_.Trim('"') })
        switch -Regex -File $csv {
            $linePattern {
                $event = ConvertFrom-Csv -InputObject $_ -Header $headings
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
        }
        foreach ($launcherPid in $markers.Keys) { Write-Host "PROC_TRACE pid=$launcherPid matched=$([int]$seen[$launcherPid])" }
    }
    if ($failure) { throw $failure }
} finally {
    if ($traceState.Monitor -and !$traceState.Monitor.HasExited) {
        $null = Start-Process -FilePath $exe -ArgumentList '/Quiet /Terminate' -PassThru
        $null = $traceState.Monitor.WaitForExit(30000)
    }
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
