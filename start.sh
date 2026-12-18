#!/bin/sh
set -eu
cd "$(dirname "$0")"
if [ -x ./sillytavern-rebuild ]; then
    exec ./sillytavern-rebuild "$@"
fi
if ! command -v cargo >/dev/null 2>&1; then
    cargo_bin="${CARGO_HOME:-${HOME:-}/.cargo}/bin"
    if [ ! -x "$cargo_bin/cargo" ]; then
        echo 'Install Rust with Cargo to build SillyTavern from source.' >&2
        exit 127
    fi
    export PATH="$cargo_bin:$PATH"
fi
cargo build --locked --release --manifest-path rust/Cargo.toml
exec "${CARGO_TARGET_DIR:-rust/target}/release/sillytavern-rebuild" "$@"
