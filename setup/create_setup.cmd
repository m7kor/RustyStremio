@echo off
setlocal

cd /d "%~dp0.."

if not defined APP_VERSION (
  for /f "tokens=3" %%V in ('findstr /b /c:"version = " app\Cargo.toml') do set "APP_VERSION=%%~V"
)

if not defined APP_VERSION (
  echo Unable to determine the application version from app\Cargo.toml.
  exit /b 1
)

echo Building RustyStremio %APP_VERSION%...
if not defined SKIP_BUILD (
  cargo build --release --package rusty-stremio
  if errorlevel 1 exit /b %errorlevel%
) else (
  echo Reusing the completed Cargo release build.
)

echo Staging the app-local MSVC runtime...
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\stage_windows_msvc_runtime.ps1 -BuildRoot "%CD%\target\release"
if errorlevel 1 exit /b %errorlevel%

echo Building the RustyStremio installer UI...
cargo build --release --locked --package rusty-stremio-installer
if errorlevel 1 exit /b %errorlevel%

set "PAYLOAD_DIR=%CD%\artifacts\installer-payload"
if exist "%PAYLOAD_DIR%" rmdir /s /q "%PAYLOAD_DIR%"
mkdir "%PAYLOAD_DIR%\licenses\mpv"
mkdir "%PAYLOAD_DIR%\licenses\selene"
copy /y "target\release\rusty-stremio.exe" "%PAYLOAD_DIR%\RustyStremio.exe" >nul
copy /y "target\release\libmpv-2.dll" "%PAYLOAD_DIR%\libmpv-2.dll" >nul
copy /y "target\release\msvc-runtime\*.dll" "%PAYLOAD_DIR%\" >nul
copy /y "target\release\licenses\mpv\LICENSE.GPL" "%PAYLOAD_DIR%\licenses\mpv\LICENSE.GPL" >nul
copy /y "target\release\licenses\mpv\LICENSE.LGPL" "%PAYLOAD_DIR%\licenses\mpv\LICENSE.LGPL" >nul
copy /y "licenses\selene\*" "%PAYLOAD_DIR%\licenses\selene\" >nul

set "INSTALLER=%CD%\artifacts\RustyStremioSetup-v%APP_VERSION%-x64.exe"
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\pack_installer.ps1 -InstallerExe "%CD%\target\release\rusty-stremio-installer.exe" -PayloadDir "%PAYLOAD_DIR%" -OutputExe "%INSTALLER%"
if errorlevel 1 exit /b %errorlevel%
rmdir /s /q "%PAYLOAD_DIR%"
set "UPDATER_PACKAGE_DIR=%CD%\artifacts\updater-package"
set "UPDATER_ARCHIVE=%CD%\artifacts\rusty-stremio-v%APP_VERSION%-x86_64-pc-windows-msvc.zip"

if not exist "%INSTALLER%" (
  echo Expected installer was not created: %INSTALLER%
  exit /b 1
)

if not exist "%UPDATER_PACKAGE_DIR%" mkdir "%UPDATER_PACKAGE_DIR%"
if exist "%UPDATER_PACKAGE_DIR%\rusty-stremio-installer.exe" del /q "%UPDATER_PACKAGE_DIR%\rusty-stremio-installer.exe"
copy /y "%INSTALLER%" "%UPDATER_PACKAGE_DIR%\rusty-stremio-installer.exe" >nul
if errorlevel 1 exit /b %errorlevel%

if exist "%UPDATER_ARCHIVE%" del /q "%UPDATER_ARCHIVE%"
tar -a -c -f "%UPDATER_ARCHIVE%" -C "%UPDATER_PACKAGE_DIR%" rusty-stremio-installer.exe
if errorlevel 1 exit /b %errorlevel%

del /q "%UPDATER_PACKAGE_DIR%\rusty-stremio-installer.exe"
rmdir "%UPDATER_PACKAGE_DIR%"

set "PORTABLE_STAGE=%CD%\artifacts\portable"
set "PORTABLE_ARCHIVE=%CD%\artifacts\rusty-stremio-v%APP_VERSION%-windows-x64-portable.zip"
if exist "%PORTABLE_STAGE%" rmdir /s /q "%PORTABLE_STAGE%"
mkdir "%PORTABLE_STAGE%\RustyStremio\licenses\mpv"
mkdir "%PORTABLE_STAGE%\RustyStremio\licenses\selene"
copy /y "target\release\rusty-stremio.exe" "%PORTABLE_STAGE%\RustyStremio\RustyStremio.exe" >nul
copy /y "target\release\libmpv-2.dll" "%PORTABLE_STAGE%\RustyStremio\libmpv-2.dll" >nul
copy /y "target\release\msvc-runtime\*.dll" "%PORTABLE_STAGE%\RustyStremio\" >nul
copy /y "target\release\licenses\mpv\LICENSE.GPL" "%PORTABLE_STAGE%\RustyStremio\licenses\mpv\LICENSE.GPL" >nul
copy /y "target\release\licenses\mpv\LICENSE.LGPL" "%PORTABLE_STAGE%\RustyStremio\licenses\mpv\LICENSE.LGPL" >nul
copy /y "licenses\selene\*" "%PORTABLE_STAGE%\RustyStremio\licenses\selene\" >nul
copy /y "setup\README-PORTABLE.txt" "%PORTABLE_STAGE%\RustyStremio\README-PORTABLE.txt" >nul
> "%PORTABLE_STAGE%\RustyStremio\portable.flag" echo portable
if exist "%PORTABLE_ARCHIVE%" del /q "%PORTABLE_ARCHIVE%"
tar -a -c -f "%PORTABLE_ARCHIVE%" -C "%PORTABLE_STAGE%" RustyStremio
if errorlevel 1 exit /b %errorlevel%
rmdir /s /q "%PORTABLE_STAGE%"

echo Installer, updater archive, and portable archive created in %CD%\artifacts.
