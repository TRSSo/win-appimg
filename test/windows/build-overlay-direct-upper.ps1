param([string] $Source, [string] $Output, [string] $Work)
$ErrorActionPreference = 'Stop'
$Source = (Resolve-Path -LiteralPath $Source).Path
$path = Join-Path $Source 'src\handles.inc'
$code = [IO.File]::ReadAllText($path)
$mark = "  while (n > Keep && Full[n - 1] == L'\\')"
$patch = @'
  /* Test only: keep the directory-root separator of a WinFsp NT volume path. */
  if (Extended && _wcsnicmp(Full + 4, L"GLOBALROOT\\Device\\Volume{", 25) == 0) {
    PCWSTR End = wcschr(Full + 4 + 25, L'}');
    if (End && End[1] == L'\\')
      Keep = (End - Full) + 2;
  }
'@
if (!$code.Contains($mark)) { throw 'Could not locate NormalizeRootDir trailing-separator handling.' }
[IO.File]::WriteAllText($path, $code.Replace($mark, $patch + [Environment]::NewLine + $mark))
$entry = Join-Path $Source 'src\ovlfs.c'
$code = [IO.File]::ReadAllText($entry)
$marker = 'int wmain(int argc, wchar_t **argv) {'
$redirect = @'
  WCHAR TestErrorPath[32768];
  DWORD TestErrorLength = GetEnvironmentVariableW(L"WIN_APPIMG_TEST_OVLFS_ERROR",
      TestErrorPath, ARRAYSIZE(TestErrorPath));
  if (TestErrorLength && TestErrorLength < ARRAYSIZE(TestErrorPath)) {
    FILE *TestError;
    _wfreopen_s(&TestError, TestErrorPath, L"w", stderr);
  }
'@
if (!$code.Contains($marker)) { throw 'Could not locate OverlayFS entry point.' }
[IO.File]::WriteAllText($entry, $code.Replace($marker, $marker + [Environment]::NewLine + $redirect))
$vswhere = Join-Path ([Environment]::GetEnvironmentVariable('ProgramFiles(x86)')) 'Microsoft Visual Studio\Installer\vswhere.exe'
$vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs) { throw 'No MSVC build tools found.' }
$vcvars = Join-Path $vs 'VC\Auxiliary\Build\vcvars64.bat'
$script = Join-Path $Source 'scripts\build.ps1'
$batch = Join-Path $Work 'build-overlay-direct.cmd'
@(
    '@echo off'
    ('call "' + $vcvars + '"')
    'if errorlevel 1 exit /b %errorlevel%'
    ('pwsh.exe -NoProfile -File "' + $script + '" -OutputPath "' + $Output + '" -Version v0.0.2')
    'exit /b %errorlevel%'
) | Set-Content -LiteralPath $batch -Encoding ascii
& cmd.exe /d /c $batch
if ($LASTEXITCODE -ne 0 -or !(Test-Path -LiteralPath $Output -PathType Leaf)) {
    throw "Could not build the test OverlayFS: $LASTEXITCODE"
}
