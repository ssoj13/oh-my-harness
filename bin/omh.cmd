@echo off
setlocal EnableExtensions
rem Windows half of the hybrid launcher. hooks.json names this file without an
rem extension; cmd.exe resolves it through PATHEXT, while POSIX shells pick the
rem extensionless sibling script. One command line, two platforms.
rem
rem CRITICAL: stdout belongs to the hook protocol - Claude Code parses it as
rem JSON. Every diagnostic and the whole cargo build below is redirected to
rem stderr, where it shows up in the hook log instead of corrupting the verdict.

set "TRIPLE=x86_64-pc-windows-msvc"
if /i "%PROCESSOR_ARCHITECTURE%"=="ARM64" set "TRIPLE=aarch64-pc-windows-msvc"
if /i "%PROCESSOR_ARCHITEW6432%"=="ARM64" set "TRIPLE=aarch64-pc-windows-msvc"

rem 1. Binary shipped with the plugin, for the common case of a matching host.
set "BIN=%~dp0%TRIPLE%\omh.exe"
if exist "%BIN%" goto run

rem 2. Binary built by an earlier run. CLAUDE_PLUGIN_DATA / PLUGIN_DATA survives
rem    plugin updates, so this cache is not rebuilt on every version bump.
set "CACHE_DIR=%CLAUDE_PLUGIN_DATA%"
if not defined CACHE_DIR set "CACHE_DIR=%PLUGIN_DATA%"
if not defined CACHE_DIR goto local
set "BIN=%CACHE_DIR%\bin\%TRIPLE%\omh.exe"
if exist "%BIN%" goto run

:local
rem 2b. Working copy built by hand. Without this a source checkout rebuilds on
rem     every single hook invocation; refreshing it stays the developer's call.
set "BIN=%~dp0..\target\release\omh.exe"
if exist "%BIN%" goto run

:build
rem 3. Build from source. First run only, and only when no prebuilt binary fits.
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
if not defined CACHE_DIR (
  set "BIN=%BUILT%"
  goto run
)
if not exist "%CACHE_DIR%\bin\%TRIPLE%" mkdir "%CACHE_DIR%\bin\%TRIPLE%" >nul 2>&1
copy /y "%BUILT%" "%CACHE_DIR%\bin\%TRIPLE%\omh.exe" >nul 2>&1
set "BIN=%CACHE_DIR%\bin\%TRIPLE%\omh.exe"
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
