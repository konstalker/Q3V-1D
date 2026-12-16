@echo off
rem Q3V#1D launcher (Rust binary). Builds it on first use if needed.
cd /d "%~dp0"

set "BIN=..\target\release\q3v1d-launcher.exe"
if not exist "%BIN%" set "BIN=..\target\debug\q3v1d-launcher.exe"
if not exist "%BIN%" (
    echo Собираю лаунчер (cargo build --release)...
    cargo build --release --manifest-path ..\Cargo.toml || exit /b 1
    set "BIN=..\target\release\q3v1d-launcher.exe"
)

start "" "%BIN%" %*
exit
