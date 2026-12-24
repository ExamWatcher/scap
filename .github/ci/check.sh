#!/usr/bin/env bash
set -euo pipefail

mode="${1:?expected native or a Rust target triple}"
mkdir -p "$HOME"
export CARGO_TERM_COLOR=always
# Debug symbols are not used by CI and inflate six targets' build caches.
export CARGO_PROFILE_DEV_DEBUG=0
export CARGO_PROFILE_TEST_DEBUG=0
# Keep caches/writable state out of the image's root-owned Rust installation.
export CARGO_HOME="$HOME/cargo"
export XWIN_CACHE_DIR="$HOME/xwin"
export CARGO_TARGET_DIR="$HOME/target"
export CARGO_NET_GIT_FETCH_WITH_CLI=true
# Optional read-only PAT for private GitHub dependencies (processor -> api).
# The helper reads the token from the environment; it never embeds it in a URL
# or cached file. HOME/.gitconfig and the source copy are not cached.
if [[ -n "${CI_REPO_TOKEN:-}" ]]; then
    git config --global credential.https://github.com.helper \
        '!f() { if [ "$1" = get ]; then printf "username=x-access-token\npassword=%s\n" "$CI_REPO_TOKEN"; fi; }; f'
fi
# The checkout stays read-only. A private copy also lets library repositories
# that do not track Cargo.lock resolve dependencies without changing checkout.
mkdir -p "$HOME/work"
cp -R /work/. "$HOME/work/"
cd "$HOME/work"
locked=()
if [[ -f Cargo.lock ]]; then
    locked=(--locked)
fi

if [[ "$mode" == native ]]; then
    cargo fmt --all -- --check
    cargo clippy "${locked[@]}" --all-targets --all-features -- -D warnings
    cargo test "${locked[@]}" --all-targets
    cargo test "${locked[@]}" --all-targets --all-features
    cargo test "${locked[@]}" --doc --all-features
    exit 0
fi

features=(--all-features)
run_tests=false
case "$mode" in
    x86_64-pc-windows-msvc|aarch64-pc-windows-msvc)
        # cargo-xwin downloads the Microsoft CRT/Windows SDK and uses clang-cl
        # and lld-link. Neither MinGW nor the Windows GNU ABI is involved.
        build=(cargo xwin build)
        # Every feature but hotpath-cpu, which hotpath refuses to build for Windows.
        features=(--features wayland-enum,hotpath-alloc)
        ;;
    aarch64-unknown-linux-gnu)
        export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
        export CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc
        export CXX_aarch64_unknown_linux_gnu=aarch64-linux-gnu-g++
        export PKG_CONFIG_ALLOW_CROSS=1
        export PKG_CONFIG_SYSROOT_DIR=/
        export PKG_CONFIG_LIBDIR=/usr/lib/aarch64-linux-gnu/pkgconfig:/usr/share/pkgconfig
        export BINDGEN_EXTRA_CLANG_ARGS_aarch64_unknown_linux_gnu='--target=aarch64-linux-gnu -I/usr/aarch64-linux-gnu/include'
        # The host is x86-64, so these tests run under user-mode emulation.
        export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER=qemu-aarch64
        run_tests=true
        build=(cargo build)
        ;;
    x86_64-unknown-linux-gnu)
        export PKG_CONFIG_LIBDIR=/usr/lib/x86_64-linux-gnu/pkgconfig:/usr/share/pkgconfig
        build=(cargo build)
        ;;
    *) echo "Unsupported CI target: $mode" >&2; exit 2 ;;
esac

# --all-targets links test harnesses/examples/binaries as well as building the
# library. Only ARM64 Linux tests also run here: x86-64 Linux tests run in the
# native job, and Windows tests in the Windows VM (check-windows.sh).
"${build[@]}" "${locked[@]}" --target "$mode" --all-targets
"${build[@]}" "${locked[@]}" --target "$mode" --all-targets "${features[@]}"

if [[ "$run_tests" == true ]]; then
    # No benches: their timings mean nothing under emulation.
    cargo test "${locked[@]}" --target "$mode" --lib --bins --tests --examples
    cargo test "${locked[@]}" --target "$mode" --lib --bins --tests --examples "${features[@]}"
    cargo test "${locked[@]}" --target "$mode" --doc "${features[@]}"
fi
