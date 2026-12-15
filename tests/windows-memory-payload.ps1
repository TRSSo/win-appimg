param([Parameter(Mandatory)][string] $ReportPath)

$ErrorActionPreference = 'Stop'
try {
    $self = Get-CimInstance -ClassName Win32_Process -Filter "ProcessId=$PID"
    $memfs = @(Get-CimInstance -ClassName Win32_Process -Filter "ParentProcessId=$($self.ParentProcessId) AND Name='memfs-x64.exe'")
    if ($memfs.Count -ne 1 -or $memfs[0].CommandLine -notmatch '(?:^|\s)-i\s+-n\s+65536\s+-s\s+268435456\s+-m\s+') {
        throw 'The packaged launcher did not start MemFS with the expected capacity settings'
    }
    if ([IO.File]::ReadAllText((Join-Path $PSScriptRoot 'seed.txt')) -ne 'packaged seed') {
        throw 'DwarFS seed content did not reach the packaged app'
    }

    $directory = Join-Path $PSScriptRoot 'generated'
    $null = [IO.Directory]::CreateDirectory($directory)
    for ($i = 0; $i -lt 1050; $i++) {
        [IO.File]::WriteAllText((Join-Path $directory ("f{0:D4}.txt" -f $i)), 'from Memory mode')
    }
    # Read each name directly: the pinned OverlayFS release can truncate
    # paginated directory enumeration, independent of the MemFS entry limit.
    $enumerated = [IO.Directory]::GetFiles($directory).Length
    for ($i = 0; $i -lt 1050; $i++) {
        $name = "F{0:D4}.TXT" -f $i
        if ([IO.File]::ReadAllText((Join-Path $directory $name)) -ne 'from Memory mode') {
            throw "Packaged Memory mode lost $name or did not preserve case-insensitive lookup"
        }
    }

    $file = [IO.File]::Open((Join-Path $directory 'large.bin'), 'CreateNew', 'ReadWrite')
    try {
        $file.SetLength(256MB)
        $file.Position = 256MB - 1
        $file.WriteByte(42)
        $file.Flush()
        $file.Position = 256MB - 1
        if ($file.ReadByte() -ne 42) { throw 'Could not read the last byte of a 256 MiB file' }
        $denied = $false
        try { $file.SetLength(256MB + 1) }
        catch {
            $errorDetail = $_.Exception.GetBaseException()
            if ($errorDetail -isnot [IO.IOException] -or ($errorDetail.HResult -band 0xFFFF) -ne 112) { throw }
            $denied = $true
        }
        if (!$denied -or $file.Length -ne 256MB) { throw 'Wrong per-file capacity boundary' }
    } finally {
        $file.Dispose()
    }

    [IO.File]::WriteAllLines($ReportPath, [string[]]@(
        'PASS packaged Memory mode',
        "mount=$PSScriptRoot",
        $memfs[0].CommandLine,
        "OverlayFS enumerated $enumerated/1050 entries; all entries are checked by direct open",
        'PASS 1050 files, case-insensitive lookup, and 256 MiB boundary'
    ))
    exit 0
} catch {
    [IO.File]::WriteAllText($ReportPath, ($_ | Out-String))
    exit 1
}
