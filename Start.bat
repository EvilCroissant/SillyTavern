@echo off
setlocal
cd /d "%~dp0"
if exist "sillytavern-rebuild.exe" (
    "sillytavern-rebuild.exe" %*
) else (
    cargo run --locked --release --manifest-path rust\Cargo.toml -- %*
)
exit /b %errorlevel%
