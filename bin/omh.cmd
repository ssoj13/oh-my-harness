@echo off
setlocal EnableExtensions
rem Windows half of the hybrid launcher. hooks.json names this file without an
rem extension; cmd.exe resolves it through PATHEXT, while POSIX shells pick the
rem extensionless sibling script. One command line, two platforms.
rem
rem CRITICAL: stdout belongs to the hook protocol - hosts parse it as JSON.
rem Every diagnostic, download, and the cargo build below is redirected to
rem stderr, where it shows up in the hook log instead of corrupting the verdict.

set "TRIPLE=x86_64-pc-windows-msvc"
if /i "%PROCESSOR_ARCHITECTURE%"=="ARM64" set "TRIPLE=aarch64-pc-windows-msvc"
if /i "%PROCESSOR_ARCHITEW6432%"=="ARM64" set "TRIPLE=aarch64-pc-windows-msvc"

rem 1. Binary shipped alongside the launcher (e.g. built via `bootstrap.py b`).
set "BIN=%~dp0%TRIPLE%\omh.exe"
if exist "%BIN%" goto run

rem 2. Stable copy in CLAUDE_PLUGIN_DATA / PLUGIN_DATA, which survives plugin updates.
set "CACHE_DIR=%CLAUDE_PLUGIN_DATA%"
if not defined CACHE_DIR set "CACHE_DIR=%PLUGIN_DATA%"
if not defined CACHE_DIR goto check_user_omh
set "BIN=%CACHE_DIR%\bin\%TRIPLE%\omh.exe"
if exist "%BIN%" goto run

:check_user_omh
rem 2b. Shared user install directory populated by `omh install` or an earlier download.
set "USER_OMH="
if defined USERPROFILE set "USER_OMH=%USERPROFILE%\.omh"
if not defined USER_OMH goto local
set "BIN=%USER_OMH%\bin\%TRIPLE%\omh.exe"
if exist "%BIN%" goto run

:local
rem 2c. Working copy built by hand in a source checkout.
set "BIN=%~dp0..\target\release\omh.exe"
if exist "%BIN%" goto run

set "DEST_ROOT=%CACHE_DIR%"
if not defined DEST_ROOT set "DEST_ROOT=%USER_OMH%"

rem 3. Auto-download verified release binary (no Rust/C toolchain required).
if "%OMH_NO_DOWNLOAD%"=="1" goto build
if not defined DEST_ROOT goto build
if /i not "%TRIPLE%"=="x86_64-pc-windows-msvc" goto build

set "PS_EXE="
where pwsh >nul 2>&1 && set "PS_EXE=pwsh"
if not defined PS_EXE where powershell >nul 2>&1 && set "PS_EXE=powershell"
if not defined PS_EXE goto build

set "OMH_MANIFEST=%~dp0..\plugin.json"
set "OMH_TRIPLE=%TRIPLE%"
set "OMH_DEST=%DEST_ROOT%"
"%PS_EXE%" -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command ^
  "$ErrorActionPreference='Stop';" ^
  "$m=$env:OMH_MANIFEST; $t=$env:OMH_TRIPLE; $d=$env:OMH_DEST;" ^
  "if(!(Test-Path -LiteralPath $m)){exit 1};" ^
  "$ver=(Get-Content -LiteralPath $m -Raw | ConvertFrom-Json).version;" ^
  "if([string]::IsNullOrWhiteSpace($ver)){exit 1};" ^
  "$fm=Join-Path $d (\".omh-download-failed-v\"+$ver);" ^
  "if((Test-Path -LiteralPath $fm) -and ((Get-Item -LiteralPath $fm).LastWriteTimeUtc -gt (Get-Date).ToUniversalTime().AddMinutes(-5))){exit 1};" ^
  "$asset=\"omh-$t.zip\"; $base=\"https://github.com/ssoj13/oh-my-harness/releases/download/v$ver\";" ^
  "$tmp=Join-Path ([IO.Path]::GetTempPath()) (\"omh-dl-\"+[guid]::NewGuid().ToString('N'));" ^
  "New-Item -ItemType Directory -Force -Path $tmp | Out-Null;" ^
  "try {" ^
  "  [Console]::Error.WriteLine(\"[omh] downloading $asset (v$ver) from GitHub Releases\");" ^
  "  $sums=Join-Path $tmp 'SHA256SUMS.txt';" ^
  "  Invoke-WebRequest -UseBasicParsing -TimeoutSec 30 -Uri \"$base/SHA256SUMS.txt\" -OutFile $sums;" ^
  "  $line=Get-Content -LiteralPath $sums | Where-Object { $_ -match ('\s+\*?'+[regex]::Escape($asset)+'$') } | Select-Object -First 1;" ^
  "  if(-not $line){throw \"$asset missing from SHA256SUMS.txt\"};" ^
  "  $expected=($line -split '\s+')[0].ToLowerInvariant();" ^
  "  $zip=Join-Path $tmp $asset;" ^
  "  Invoke-WebRequest -UseBasicParsing -TimeoutSec 60 -Uri \"$base/$asset\" -OutFile $zip;" ^
  "  $actual=(Get-FileHash -Algorithm SHA256 -LiteralPath $zip).Hash.ToLowerInvariant();" ^
  "  if($actual -ne $expected){throw \"checksum mismatch for $asset (expected $expected, got $actual)\"};" ^
  "  $out=Join-Path $tmp 'out';" ^
  "  Expand-Archive -LiteralPath $zip -DestinationPath $out -Force;" ^
  "  $src=Join-Path $out 'omh.exe';" ^
  "  if(!(Test-Path -LiteralPath $src)){throw \"omh.exe not found inside $asset\"};" ^
  "  $destDir=Join-Path $d \"bin\$t\";" ^
  "  New-Item -ItemType Directory -Force -Path $destDir | Out-Null;" ^
  "  $tmpBin=Join-Path $destDir (\".omh.exe.$PID\");" ^
  "  Copy-Item -LiteralPath $src -Destination $tmpBin -Force;" ^
  "  Move-Item -LiteralPath $tmpBin -Destination (Join-Path $destDir 'omh.exe') -Force;" ^
  "  if(Test-Path -LiteralPath $fm){Remove-Item -LiteralPath $fm -Force -ErrorAction SilentlyContinue};" ^
  "  exit 0" ^
  "} catch {" ^
  "  [Console]::Error.WriteLine(\"[omh] download failed: $($_.Exception.Message)\");" ^
  "  try { New-Item -ItemType Directory -Force -Path $d | Out-Null; Set-Content -LiteralPath $fm -Value '' -ErrorAction SilentlyContinue } catch {};" ^
  "  exit 1" ^
  "} finally { Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue }"
if errorlevel 1 goto build
set "BIN=%DEST_ROOT%\bin\%TRIPLE%\omh.exe"
if exist "%BIN%" goto run

:build
rem 4. Build from source. First run only, and only when no release binary fits.
where cargo >nul 2>&1
if errorlevel 1 (
  echo [omh] no prebuilt binary for %TRIPLE% and cargo is not on PATH 1>&2
  goto fail_open
)
echo [omh] building runtime for %TRIPLE%, first run only 1>&2
cargo build --release --quiet --manifest-path "%~dp0..\Cargo.toml" 1>&2
if errorlevel 1 (
  echo [omh] build failed; hook skipped 1>&2
  goto fail_open
)

set "BUILT=%~dp0..\target\release\omh.exe"
if not defined DEST_ROOT (
  set "BIN=%BUILT%"
  goto run
)
if not exist "%DEST_ROOT%\bin\%TRIPLE%" mkdir "%DEST_ROOT%\bin\%TRIPLE%" >nul 2>&1
copy /y "%BUILT%" "%DEST_ROOT%\bin\%TRIPLE%\omh.exe" >nul 2>&1
set "BIN=%DEST_ROOT%\bin\%TRIPLE%\omh.exe"
if not exist "%BIN%" set "BIN=%BUILT%"

:run
rem A missing binary must not block the session: exit 0 and say nothing.
rem Avoid `if (...)` blocks expanding `%BIN%`, which abort cmd.exe on paths with `)`.
if exist "%BIN%" goto exec
echo [omh] runtime not found at "%BIN%" 1>&2

:fail_open
set "IS_AGY=0"
set "IS_PRE=0"
:fail_loop
if "%~1"=="" goto fail_emit
if /i "%~1"=="--dialect=antigravity" set "IS_AGY=1"
if /i "%~1"=="--dialect" if /i "%~2"=="antigravity" set "IS_AGY=1"
if /i "%~1"=="pre-tool" set "IS_PRE=1"
shift
goto fail_loop
:fail_emit
if "%IS_AGY%"=="1" (
  if "%IS_PRE%"=="1" (
    echo {"decision":"allow"}
  ) else (
    echo {}
  )
)
exit /b 0

:exec
"%BIN%" %*
