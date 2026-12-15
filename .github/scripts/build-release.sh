#!/usr/bin/env bash
set -euo pipefail

# Panics abort without a message, so nothing reads unwind tables.
unix='-Z stack-protector=strong -C force-unwind-tables=no'
linux="$unix -C link-arg=-Wl,--build-id=none -C link-arg=-Wl,-z,noseparate-code"
case "$TARGET" in
  x86_64-pc-windows-msvc) flags='-C control-flow-guard -C link-arg=/CETCOMPAT' ;;
  aarch64-pc-windows-msvc) flags='-C control-flow-guard' ;;
  # A segment takes at least one page, which is 16 KB on Apple silicon.
  *-apple-darwin) flags="$unix -C link-arg=-Wl,-dead_strip_dylibs -C link-arg=-Wl,-no_data_const" ;;
  # Compact relocations would raise the required glibc version.
  *-linux-gnu) flags="$linux" ;;
  *-linux-musl)
    flags="$linux -C target-feature=+crt-static -C link-arg=-Wl,--pack-dyn-relocs=relr"
    flags+=' -Z unstable-options -C link-self-contained=+linker -C linker-features=+lld'
    ;;
  *) printf 'Unsupported release target %s\n' "$TARGET" >&2; exit 1 ;;
esac
# No message may depend on debug formatting, which prints nothing here.
flags+=' -Z location-detail=none -Z fmt-debug=none'
flags+=' --cfg sha2_backend="soft" --cfg sha2_backend_soft="compact"'

rustup toolchain install "$RELEASE_TOOLCHAIN" --profile minimal --target "$TARGET" --component rust-src
RUSTFLAGS="$flags" CARGO_PROFILE_RELEASE_PANIC=immediate-abort \
  cargo +"$RELEASE_TOOLCHAIN" build --locked --release --target "$TARGET" --bin caffeinate \
    -Z build-std=std,panic_abort -Z build-std-features=optimize_for_size -Z panic-immediate-abort
