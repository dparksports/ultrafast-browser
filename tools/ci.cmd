@echo off
rem Local CI for cmd.exe: mirrors ci.sh (fmt, clippy -D warnings, tests, build).
rem Optional environment:
rem   UF_TOOLCHAIN  rustup toolchain to build with when the default one cannot
rem                 link (no MSVC on Windows), e.g. stable-x86_64-pc-windows-gnu
rem   UF_MINGW_BIN  directory of the C compiler that toolchain needs (mingw64\bin)
setlocal
set "PATH=%USERPROFILE%\.cargo\bin;%PATH%"
if defined UF_MINGW_BIN set "PATH=%UF_MINGW_BIN%;%PATH%"
set "CARGO_HTTP_CHECK_REVOKE=false"
set "CARGO=cargo"
if defined UF_TOOLCHAIN set "CARGO=cargo +%UF_TOOLCHAIN%"

rem rustfmt always comes from the default toolchain (a minimal install may lack it)
echo [ci] cargo fmt --all --check
cargo fmt --all --check || exit /b 1

echo [ci] cargo clippy --workspace --all-targets -- -D warnings
%CARGO% clippy --workspace --all-targets -- -D warnings || exit /b 1

echo [ci] cargo test --workspace --exclude ultrafast
%CARGO% test --workspace --exclude ultrafast || exit /b 1

echo [ci] cargo build --workspace
%CARGO% build --workspace || exit /b 1

echo [ci] OK
