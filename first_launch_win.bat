@echo off

cd /d "%~dp0/engines"

findstr /C:"windows" "%~dp0engines\mod_tree\branch.txt" >nul
if errorlevel 1 (
    echo windows>> "%~dp0engines\mod_tree\branch.txt"
)

rem Собираем Rust-лаунчер и запускаем первый запуск (base + моды).
where cargo >nul 2>nul
if errorlevel 1 (
    echo Ошибка: не найден cargo. Установите Rust: https://rustup.rs
    exit /b 1
)
cargo build --release --manifest-path ..\Cargo.toml || exit /b 1
start ..\target\release\q3v1d-launcher.exe first-launch

cd /d "%~dp0"

set "shortcutName=%USERPROFILE%\Desktop\Q3V#1D.lnk"
set "targetPath=%~dp0engines\launch.bat"
set "iconPath=%~dp0engines\icons\b3.ico"
set "workingDir=%~dp0engines"

powershell -Command "$ws = New-Object -ComObject WScript.Shell; $s = $ws.CreateShortcut(\"%shortcutName%\"); $s.TargetPath = \"%targetPath%\"; $s.IconLocation = \"%iconPath%\"; $s.WorkingDirectory = \"%workingDir%\"; $s.Save()"
exit
