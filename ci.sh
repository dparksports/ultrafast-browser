#!/usr/bin/env bash
# Local CI — mirrors .github/workflows/ci.yml
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
# ring (rustls TLS) needs a C compiler on the windows-gnu toolchain.
[ -d "$HOME/tools/mingw64/bin" ] && export PATH="$HOME/tools/mingw64/bin:$PATH"
# UF_MINGW_BIN points at that compiler elsewhere; UF_TOOLCHAIN selects a rustup
# toolchain when the default one cannot link (e.g. stable-x86_64-pc-windows-gnu).
[ -n "${UF_MINGW_BIN:-}" ] && export PATH="$UF_MINGW_BIN:$PATH"
CARGO="${UF_TOOLCHAIN:+cargo +$UF_TOOLCHAIN}"
CARGO="${CARGO:-cargo}"
# Windows schannel can fail TLS revocation checks behind proxies; relax for cargo downloads.
export CARGO_HTTP_CHECK_REVOKE=false

echo "[ci] cargo fmt --check"
cargo fmt --all --check

echo "[ci] cargo clippy -D warnings"
$CARGO clippy --workspace --all-targets -- -D warnings

echo "[ci] cargo test (windowless crates)"
$CARGO test --workspace --exclude ultrafast

echo "[ci] cargo build"
$CARGO build --workspace

echo "[ci] OK"
