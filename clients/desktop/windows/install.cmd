@echo off
rem CopySync for Windows - per-user install, no admin rights needed.
rem   install.cmd            install or upgrade (run from the unzipped folder)
rem   install.cmd uninstall  remove (settings/history in %APPDATA%\copysync are kept)
rem
rem Installs into %LOCALAPPDATA%\Programs\CopySync. That folder is writable by the
rem user, which is what lets the app replace its own executables when the paired
rem server publishes a new release (auto-update). Do not install it under
rem Program Files.
setlocal
set "DEST=%LOCALAPPDATA%\Programs\CopySync"
set "RUN=HKCU\Software\Microsoft\Windows\CurrentVersion\Run"
set "LNK=%APPDATA%\Microsoft\Windows\Start Menu\Programs\CopySync.lnk"

taskkill /f /im copysync-gui.exe >nul 2>&1
taskkill /f /im copysync-agent.exe >nul 2>&1
ping -n 2 127.0.0.1 >nul

if /i "%~1"=="uninstall" (
  reg delete "%RUN%" /v CopySync /f >nul 2>&1
  del "%LNK%" >nul 2>&1
  rmdir /s /q "%DEST%" 2>nul
  echo CopySync removed.
  exit /b 0
)

if not exist "%~dp0copysync-agent.exe" (echo copysync-agent.exe not found next to install.cmd & exit /b 1)
if not exist "%~dp0copysync-gui.exe" (echo copysync-gui.exe not found next to install.cmd & exit /b 1)
if not exist "%DEST%" mkdir "%DEST%"
copy /y "%~dp0copysync-agent.exe" "%DEST%\" >nul || goto fail
copy /y "%~dp0copysync-gui.exe" "%DEST%\" >nul || goto fail
del "%DEST%\*.old" "%DEST%\*.new" >nul 2>&1

rem Drop the downloaded-from-internet mark (SmartScreen prompt) and add a Start menu entry.
powershell -NoProfile -ExecutionPolicy Bypass -Command "Get-ChildItem -LiteralPath $env:DEST -Filter *.exe | Unblock-File; $s=(New-Object -ComObject WScript.Shell).CreateShortcut($env:LNK); $s.TargetPath=$env:DEST+'\copysync-gui.exe'; $s.WorkingDirectory=$env:DEST; $s.Save()"

rem Sync runs from login on (the agent; same entry the app's autostart toggle manages).
reg add "%RUN%" /v CopySync /t REG_SZ /d "\"%DEST%\copysync-agent.exe\" serve" /f >nul || goto fail

echo CopySync installed to %DEST%
if /i not "%~1"=="/nostart" start "" "%DEST%\copysync-gui.exe"
exit /b 0

:fail
echo Install failed.
exit /b 1
