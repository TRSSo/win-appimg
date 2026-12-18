# Called by notepad-worker.ps1 after it verifies the standard account and loads NotepadProbe.
$ErrorActionPreference = 'Stop'
$arms = @('direct', 'read-only', 'write', 'write-temp', 'write-memory')
$repetitions = 7
$settingsRoot = Join-Path $PSScriptRoot 'benchmark-settings'
$directFixture = Join-Path $PSScriptRoot 'benchmark-direct'
foreach ($mode in $arms) {
    $settings = [IO.Directory]::CreateDirectory((Join-Path $settingsRoot $mode)).FullName
    Copy-Item -LiteralPath (Join-Path $directFixture 'config.xml') -Destination $settings
    Copy-Item -LiteralPath (Join-Path $directFixture 'langs.model.xml') -Destination (Join-Path $settings 'langs.xml')
}

function Measure-Startup([string] $Mode) {
    $direct = $Mode -eq 'direct'
    if ($direct) {
        $root = Join-Path $PSScriptRoot 'benchmark-direct'
        $program = Join-Path $root 'notepad++.exe'
        $info = [Diagnostics.ProcessStartInfo]::new($program)
        $info.WorkingDirectory = $root
        foreach ($arg in '-multiInst', '-nosession', (Join-Path $root 'probe.txt')) { $info.ArgumentList.Add($arg) }
    } else {
        $program = Join-Path $PSScriptRoot "benchmark-$Mode.exe"
        $info = [Diagnostics.ProcessStartInfo]::new($program)
        $info.WorkingDirectory = $PSScriptRoot
    }
    # Notepad++ needs writable settings even when its executable/image is read-only.
    $info.ArgumentList.Add("-settingsDir=$(Join-Path $settingsRoot $Mode)")
    $info.UseShellExecute = $false
    if ([NotepadProbe]::FindReadyWindow('probe.txt', 'original') -ne [IntPtr]::Zero) {
        throw 'A previous benchmark window is still open.'
    }

    $app = $null
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $launcher = [Diagnostics.Process]::Start($info)
    try {
        do {
            $window = [NotepadProbe]::FindReadyWindow('probe.txt', 'original')
            if ($window -ne [IntPtr]::Zero) { break }
            if ($launcher.HasExited) { throw "$Mode exited before the document was ready." }
            Start-Sleep -Milliseconds 10
        } while ($clock.ElapsedMilliseconds -lt 20000)
        $clock.Stop()
        if ($window -eq [IntPtr]::Zero) {
            $seen = @(Get-CimInstance Win32_Process -Filter "ProcessId = $($launcher.Id) OR ParentProcessId = $($launcher.Id)" |
                ForEach-Object { "$($_.Name) [$([NotepadProbe]::WindowTitles($_.ProcessId))] $($_.CommandLine)" })
            throw "$Mode did not load the document within 20 seconds. Processes and visible windows: $($seen -join '; ')"
        }
        $readyMs = $clock.Elapsed.TotalMilliseconds

        # Validate the window/process and mount topology after stopping the timer.
        $pidSeen = [NotepadProbe]::WindowPid($window)
        if ($direct) {
            if ($pidSeen -ne $launcher.Id) { throw 'Direct-control window belongs to a different process.' }
            $app = $launcher
        } else {
            $children = @(Get-CimInstance Win32_Process -Filter "ParentProcessId = $($launcher.Id)")
            $editor = $children | Where-Object { $_.ProcessId -eq $pidSeen -and $_.Name -eq 'notepad++.exe' }
            if (!$editor -or 'dwarfs.exe' -notin $children.Name -or
                ('ovlfs.exe' -in $children.Name) -ne ($Mode -ne 'read-only') -or
                ('memfs-x64.exe' -in $children.Name) -ne ($Mode -eq 'write-memory')) {
                throw "Unexpected process topology for $Mode."
            }
            $root = Split-Path -Parent $editor.ExecutablePath
            $session = Split-Path -Parent $root
            if ((Split-Path -Parent $session) -ine $env:TEMP -or
                !([IO.File]::GetAttributes($root) -band [IO.FileAttributes]::ReparsePoint) -or
                !$editor.CommandLine.Contains((Join-Path $root 'probe.txt'), [StringComparison]::OrdinalIgnoreCase)) {
                throw "Expected document on a mounted directory for $Mode."
            }
            $app = [Diagnostics.Process]::GetProcessById($pidSeen)
        }
        $null = $app.Handle
        [NotepadProbe]::PostCommand($window, 41011)
        if (!$app.WaitForExit(15000) -or $app.get_ExitCode() -ne 0) { throw "$Mode editor did not exit cleanly." }
        if (!$direct) {
            if (!$launcher.WaitForExit(15000) -or $launcher.get_ExitCode() -ne 0 -or (Test-Path -LiteralPath $session)) {
                throw "$Mode launcher did not clean up."
            }
            foreach ($child in $children) {
                if (Get-Process -Id $child.ProcessId -ErrorAction SilentlyContinue) { throw "$Mode left a child process behind." }
            }
        }
        return $readyMs
    } finally {
        if (!$launcher.HasExited) {
            $launcher.Kill($true)
            $null = $launcher.WaitForExit(10000)
        }
        if ($app -and !$direct) { $app.Dispose() }
        $launcher.Dispose()
    }
}

function Format-Ms([double] $Value) { $Value.ToString('F1', [Globalization.CultureInfo]::InvariantCulture) }

# Prime each path once; then rotate arm order so no mode is always first or last.
foreach ($mode in $arms) {
    Write-Host "Warming up $mode"
    $null = Measure-Startup $mode
}
$samples = [Collections.Generic.List[object]]::new()
for ($round = 0; $round -lt $repetitions; $round++) {
    for ($i = 0; $i -lt $arms.Count; $i++) {
        $mode = $arms[($i + $round) % $arms.Count]
        $ms = Measure-Startup $mode
        $samples.Add([pscustomobject]@{ round = $round + 1; mode = $mode; startup_ms = (Format-Ms $ms) })
        Write-Host "Startup $($round + 1)/${repetitions}: $mode $(Format-Ms $ms) ms"
    }
}
$result = [Collections.Generic.List[string]]::new()
$result.Add('## Windows startup benchmark (standard account, warmed caches)')
$result.Add('')
$result.Add('Launch request to visible Notepad++ window with the expected document loaded. Includes mount setup, excludes packaging, dependency installation, verification and shutdown. All modes use equivalent writable per-mode settings outside the image. First run per mode discarded. Each sample uses a new process; this is not cold-disk timing.')
$result.Add('')
$result.Add('| Launch mode | Samples | Median | Min–max |')
$result.Add('| --- | ---: | ---: | ---: |')
foreach ($mode in $arms) {
    $ordered = @($samples | Where-Object mode -eq $mode | ForEach-Object { [double]::Parse($_.startup_ms, [Globalization.CultureInfo]::InvariantCulture) } | Sort-Object)
    $mid = [int][Math]::Floor($ordered.Count / 2)
    $result.Add("| $mode | $($ordered.Count) | $(Format-Ms $ordered[$mid]) ms | $(Format-Ms $ordered[0])–$(Format-Ms $ordered[-1]) ms |")
}
$result.Add('')
$result.Add('<details><summary>Raw samples (ms)</summary>')
$result.Add('')
$result.Add('~~~csv')
foreach ($line in ($samples | ConvertTo-Csv -NoTypeInformation)) { $result.Add($line) }
$result.Add('~~~')
$result.Add('')
$result.Add('</details>')
$result | Set-Content -LiteralPath (Join-Path $PSScriptRoot 'result.md') -Encoding utf8
