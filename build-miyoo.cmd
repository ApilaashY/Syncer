@echo off
rem Builds the handheld client for the Miyoo Mini+. Needs only Rust (https://rustup.rs).
setlocal
set TARGET=armv7-unknown-linux-musleabihf
cd /d "%~dp0"

rustup target add %TARGET% || goto failed
cargo build --release --bin client --target %TARGET% || goto failed

echo.
echo Built: %~dp0target\%TARGET%\release\client
echo Copy it over the client program in App\Syncer on the SD card.
exit /b 0

:failed
echo.
echo Build failed.
exit /b 1
