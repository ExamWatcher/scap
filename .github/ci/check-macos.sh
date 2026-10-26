#!/usr/bin/env bash
set -euo pipefail

target="${1:?expected a Darwin Rust target triple}"
case "$target" in
    x86_64-apple-darwin|aarch64-apple-darwin) ;;
    *) echo "Unsupported macOS CI target: $target" >&2; exit 2 ;;
esac
if [[ "$(uname -s)" != Darwin ]]; then
    echo 'This check must run on the native macOS runner.' >&2
    exit 2
fi

export CARGO_TERM_COLOR=always
export CARGO_NET_GIT_FETCH_WITH_CLI=true
export CARGO_PROFILE_DEV_DEBUG=0
export CARGO_PROFILE_TEST_DEBUG=0
export MACOSX_DEPLOYMENT_TARGET=13.0
export SDKROOT
SDKROOT=$(xcrun --sdk macosx --show-sdk-path)

# Keep PAT configuration process-local: never rewrite the Mac user's global Git
# configuration or persist a token in a URL, keychain, or cache.
if [[ -n "${CI_REPO_TOKEN:-}" ]]; then
    # An empty helper resets inherited helpers before adding the CI token.
    # Otherwise keychain/gh helpers can supply different credentials first.
    export GIT_CONFIG_COUNT=2
    export GIT_CONFIG_KEY_0=credential.https://github.com.helper
    export GIT_CONFIG_VALUE_0=''
    export GIT_CONFIG_KEY_1=credential.https://github.com.helper
    export GIT_CONFIG_VALUE_1='!f() { if [ "$1" = get ]; then printf "username=x-access-token\npassword=%s\n" "$CI_REPO_TOKEN"; fi; }; f'
fi

locked=()
if [[ -f Cargo.lock ]]; then
    locked=(--locked)
fi

# Both ARM64 and Intel are linked against the real Apple SDK. --all-targets
# includes examples and test harnesses, not just rlibs.
cargo build "${locked[@]}" --target "$target" --all-targets
cargo build "${locked[@]}" --target "$target" --all-targets --all-features

host=$(rustc -vV | awk '/^host:/ {print $2}')
if [[ "$target" == "$host" ]]; then
    cargo test "${locked[@]}" --target "$target" --all-targets
    cargo test "${locked[@]}" --target "$target" --all-targets --all-features
    cargo test "${locked[@]}" --target "$target" --doc --all-features
else
    echo "Compiled $target tests; execution requires an Intel Mac or Rosetta."
fi
