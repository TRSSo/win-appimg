param(
    [Parameter(Mandatory)] [string] $Source,
    [Parameter(Mandatory)] [string] $Output,
    [Parameter(Mandatory)] [string] $Work
)
$ErrorActionPreference = 'Stop'
$Source = (Resolve-Path -LiteralPath $Source).Path
$src = Join-Path $Source 'src'
$entry = Join-Path $src 'ovlfs.c'
$code = [IO.File]::ReadAllText($entry)
if (!$code.Contains('#include "state.inc"') -or !$code.Contains('  R = FspFileSystemStartDispatcher(FileSystem, Threads);')) {
    throw 'Unexpected OverlayFS source layout.'
}
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'overlay-open-trace.inc') -Destination $src
$code = $code.Replace('#include "state.inc"', "#include ""state.inc""`n#include ""overlay-open-trace.inc""")
$code = $code.Replace('  R = FspFileSystemStartDispatcher(FileSystem, Threads);', "  TestStartCalls();`n  R = FspFileSystemStartDispatcher(FileSystem, Threads);")
[IO.File]::WriteAllText($entry, $code)
$callbackPat = '(?m)^static (?:NTSTATUS|VOID) (Ovl\w+)\([^\{;]*\)\s*\{'
$tagged = [Collections.Generic.HashSet[string]]::new()
foreach ($inc in Get-ChildItem -LiteralPath $src -Filter '*.inc' | Where-Object Name -ne 'overlay-open-trace.inc') {
    $content = [IO.File]::ReadAllText($inc.FullName)
    $revised = [regex]::Replace($content, $callbackPat, {
        param($Match)
        $name = $Match.Groups[1].Value
        $null = $tagged.Add($name)
        return $Match.Value + (' TestCallback = "' + $name + '";')
    })
    if ($revised -cne $content) { [IO.File]::WriteAllText($inc.FullName, $revised) }
}
foreach ($name in 'OvlGetSecurityByName', 'OvlOpen', 'OvlReadDirectory', 'OvlResolveReparsePoints') {
    if (!$tagged.Contains($name)) { throw "Callback missing from instrumentation: $name" }
}
$vswhere = Join-Path ([Environment]::GetEnvironmentVariable('ProgramFiles(x86)')) 'Microsoft Visual Studio\Installer\vswhere.exe'
$vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs) { throw 'No MSVC build tools found.' }
$vcvars = Join-Path $vs 'VC\Auxiliary\Build\vcvars64.bat'
$script = Join-Path $Source 'scripts\build.ps1'
$batch = Join-Path $Work 'build-overlay-trace.cmd'
@(
    '@echo off'
    ('call "' + $vcvars + '"')
    'if errorlevel 1 exit /b %errorlevel%'
    ('pwsh.exe -NoProfile -File "' + $script + '" -OutputPath "' + $Output + '" -Version v0.0.2')
    'exit /b %errorlevel%'
) | Set-Content -LiteralPath $batch -Encoding ascii
& cmd.exe /d /c $batch
if ($LASTEXITCODE -ne 0 -or !(Test-Path -LiteralPath $Output -PathType Leaf)) {
    throw "Could not build the instrumented OverlayFS: $LASTEXITCODE"
}
