@echo off
setlocal enabledelayedexpansion

REM ============================================================
REM dyl-player Windows packaging script (bat version)
REM Equivalent to package_windows.sh, no git-bash/cygwin required
REM
REM Usage:
REM   package_windows.bat              Build then package
REM   package_windows.bat --no-build   Use existing exe
REM   package_windows.bat --zip        Also create zip archive
REM   set DYL_FFMPEG_DIR=C:\path\to\ffmpeg package_windows.bat
REM ============================================================

REM --- Save script directory before shift corrupts %~dp0 ---
set SCRIPT_DIR=%~dp0

REM --- Parse arguments ---
set BUILD=1
set ZIP=0
:parse_args
if "%~1"=="" goto args_done
if /i "%~1"=="--no-build" goto no_build
if /i "%~1"=="--zip" goto zip_arg
if /i "%~1"=="--help" goto usage
echo ERROR: Unknown argument %~1
exit /b 2

:no_build
set BUILD=0
shift
goto parse_args

:zip_arg
set ZIP=1
shift
goto parse_args

:args_done

REM --- Locate repo root ---
for %%I in ("%SCRIPT_DIR%..") do set REPO=%%~fI
set EXE=%REPO%\target\release\dyl-player.exe
set DIST=%REPO%\dist\dyl-player-windows-x64
set PS1=%SCRIPT_DIR%package_windows.ps1

REM --- 1. Build ---
if %BUILD%==1 (
    echo ==^> cargo build --release -p dyl-player
    cargo build --release -p dyl-player
    if errorlevel 1 goto build_failed
)
if not exist "%EXE%" goto no_exe

REM --- 2. Locate FFmpeg DLL directory ---
set FFMPEG_BIN=
if defined DYL_FFMPEG_DIR (
    if exist "%DYL_FFMPEG_DIR%\bin" (
        set FFMPEG_BIN=%DYL_FFMPEG_DIR%\bin
    )
)
if not defined FFMPEG_BIN if defined FFMPEG_DIR (
    if exist "%FFMPEG_DIR%\bin" (
        set FFMPEG_BIN=%FFMPEG_DIR%\bin
    )
)
if not defined FFMPEG_BIN (
    for %%P in ("%PATH:;=" "%") do (
        if not defined FFMPEG_BIN (
            for /f "delims=" %%F in ('dir /b "%%~P\avformat-*.dll" 2^>nul') do (
                set FFMPEG_BIN=%%~P
            )
        )
    )
)
if not defined FFMPEG_BIN goto no_ffmpeg
echo ==^> FFmpeg DLL source: %FFMPEG_BIN%

REM --- 3. PowerShell: compute transitive closure + copy files ---
if not exist "%PS1%" goto no_ps1
powershell -NoProfile -ExecutionPolicy Bypass -File "%PS1%" -ExePath "%EXE%" -FfmpegBin "%FFMPEG_BIN%" -Dist "%DIST%"
set PS_EXIT=%ERRORLEVEL%
if not "%PS_EXIT%"=="0" goto ps_failed

REM --- 4. Self-test: strip FFmpeg from PATH, run exe from dist ---
REM Loader search order: exe directory -> System32 -> PATH
REM PATH must not contain FFmpeg, otherwise missing DLLs go unnoticed
set _SAVE_PATH=%PATH%
set PATH=%SystemRoot%\System32;%SystemRoot%
pushd "%DIST%"
dyl-player.exe --help >nul 2>&1
set TEST_EXIT=%ERRORLEVEL%
popd
set PATH=%_SAVE_PATH%
set _SAVE_PATH=
if not "%TEST_EXIT%"=="0" goto selftest_failed
echo ==^> Load test passed: dist directory has complete dependency closure

if not exist "%DIST%\vcruntime140.dll" (
    echo NOTE: dist does not contain vcruntime140.dll; the test above passed
    echo       via the local System32 copy. Clean machines need VC++ runtime.
)

REM --- 5. Optional zip ---
if %ZIP%==1 (
    set ARC=%REPO%\dist\dyl-player-windows-x64.zip
    if exist "!ARC!" del "!ARC!"
    powershell -NoProfile -Command "Compress-Archive -Path '!DIST!\*' -DestinationPath '!ARC!' -Force"
    echo ==^> dyl-player-windows-x64.zip
)

REM --- 6. Summary ---
echo.
echo ==^> %DIST%
for %%F in ("%DIST%\*") do (
    set FNAME=%%~nxF
    set FSIZE=%%~zF
    set /a FKB=FSIZE/1024
    echo     !FNAME!  !FKB! KB
)
echo.
echo Three things to check before sending to users (script cannot judge these):
echo   1. Chinese fonts: kernel only reads %%WINDIR%%\Fonts (Microsoft YaHei etc.),
echo      not the program directory. On stripped/LTSC machines without Chinese fonts,
echo      subtitles and danmaku will show as tofu blocks.
echo   2. Console window: exe is console subsystem, will show a black window on double-click.
echo      For clean release, add windows_subsystem to dyl-player.
echo   3. FFmpeg is LGPL build: include license and source code acquisition info.

exit /b 0

REM --- Error handlers ---
:build_failed
echo ERROR: cargo build failed
exit /b 1

:no_exe
echo ERROR: Cannot find %EXE% (build first, or use --no-build)
exit /b 1

:no_ffmpeg
echo ERROR: Cannot find FFmpeg shared library directory.
echo        Set DYL_FFMPEG_DIR or FFMPEG_DIR to the build-time FFmpeg installation.
echo        Example: set DYL_FFMPEG_DIR=C:\Devs\vcpkg\installed\x64-windows
exit /b 1

:no_ps1
echo ERROR: Cannot find %PS1%
exit /b 1

:ps_failed
echo ERROR: Packaging step failed (exit %PS_EXIT%)
exit /b %PS_EXIT%

:selftest_failed
echo ERROR: exe in dist failed to run (likely missing DLLs)
exit /b 1

:usage
echo Usage: package_windows.bat [--no-build] [--zip]
echo.
echo   --no-build  Use existing target\release\dyl-player.exe
echo   --zip       Also create dist\dyl-player-windows-x64.zip
echo.
echo Environment variables:
echo   DYL_FFMPEG_DIR  FFmpeg shared build root (contains bin\*.dll)
echo   FFMPEG_DIR       Same as above, alternate
exit /b 0